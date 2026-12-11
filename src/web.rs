//! The built-in page and the JSON API.
//!
//! Never logged: names, emails, phone numbers, notes, cancel tokens, SMTP, Google or calendar credentials.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use lettre::Address;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::booking::{self, Booking};
use crate::caldav::CalDav;
use crate::config::Config;
use crate::gcal::Google;
use crate::hosts;
use crate::http::{self, Jobs, Limits, client_ip, read_body, reply};
use crate::limiter::Limiter;
use crate::mail::Mailer;
use crate::notify;
use crate::schedule::Day;
use crate::slack::Slack;
use crate::store::{self, Booked, Taken};

/// Stands for "everyone" in the site-wide booking ceiling.
const SITE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
/// Booking attempts (including ones that find the slot gone) per address per hour.
const BOOKINGS_PER_HOUR: usize = 6;
/// Slot list reads per address per minute: far more than a person, far less than a scraper.
const SLOT_READS_PER_MINUTE: usize = 60;
/// Cancel link opens and confirmations per address per ten minutes.
const CANCELS_PER_TEN_MINUTES: usize = 20;
/// Bookings API reads per address per minute: a poller asks every few seconds at the most.
const API_READS_PER_MINUTE: usize = 120;
/// Host card reads per address per minute: one for each page that is opened.
const HOST_READS_PER_MINUTE: usize = 60;
/// How long a browser may keep a photo without asking again.
const PHOTO_CACHE: &str = "public, max-age=86400";

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const APP_CSS: &str = include_str!("../assets/app.css");

/// One file of the page, held ready to send, with a fingerprint so a browser that already has it is
/// told so instead of being sent it again.
struct Asset {
    content_type: HeaderValue,
    body: Bytes,
    etag: HeaderValue,
}

impl Asset {
    fn new(content_type: &'static str, body: Bytes) -> Self {
        let tag: String = Sha256::digest(&body)
            .iter()
            .take(12)
            .map(|b| format!("{b:02x}"))
            .collect();
        Self {
            content_type: HeaderValue::from_static(content_type),
            // hex between quotes is always a valid header value
            etag: HeaderValue::from_str(&format!("\"{tag}\""))
                .unwrap_or(HeaderValue::from_static("\"0\"")),
            body,
        }
    }

    fn serve(&self, request: &HeaderMap) -> Response {
        let etag = (header::ETAG, self.etag.clone());
        let has_it = request
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|tag| tag.trim().trim_start_matches("W/") == self.etag)
            });
        if has_it {
            return (StatusCode::NOT_MODIFIED, [etag]).into_response();
        }
        let content_type = (header::CONTENT_TYPE, self.content_type.clone());
        ([content_type, etag], Body::from(self.body.clone())).into_response()
    }
}

pub struct App {
    pub cfg: Config,
    pub mailer: Option<Mailer>,
    pub google: Option<Google>,
    pub caldav: Option<CalDav>,
    pub store: Taken,
    /// Where each booking and cancellation is also announced, when `SLACK_WEBHOOK_URL` is set.
    pub slack: Option<Slack>,
    /// Bookings and cancellations in progress: they finish even if their request goes away.
    pub jobs: Jobs,
    book_limiter: Limiter,
    slots_limiter: Limiter,
    cancel_limiter: Limiter,
    api_limiter: Limiter,
    hosts_limiter: Limiter,
    /// New bookings per hour across all visitors (`MAX_BOOKINGS_PER_HOUR`).
    site_limiter: Limiter,
    pub limits: Limits,
    index: Asset,
    /// The page for each host's link, with that host in its title and link preview.
    host_pages: HashMap<String, Asset>,
    js: Asset,
    css: Asset,
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

pub type Shared = Arc<App>;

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
        caldav: Option<CalDav>,
        store: Taken,
        limits: Limits,
    ) -> Result<Shared, String> {
        let headers = http::security_headers(&cfg)?;
        let slack = cfg.slack_webhook.as_deref().map(Slack::new).transpose()?;
        let css = format!(
            ":root{{--accent:{};--accent-ink:{}}}\n{APP_CSS}",
            cfg.accent,
            ink_for(&cfg.accent)
        );
        let host_pages: HashMap<String, Asset> = cfg
            .hosts
            .iter()
            .map(|h| {
                let html = hosts::page(INDEX_HTML, h, &cfg.public_url);
                let page = Asset::new("text/html; charset=utf-8", Bytes::from(html));
                (h.key.clone(), page)
            })
            .collect();
        let hour = Duration::from_secs(3600);
        Ok(Arc::new(App {
            site_limiter: Limiter::new(cfg.max_bookings_per_hour.max(1), hour),
            limits,
            cfg,
            mailer,
            google,
            caldav,
            store,
            slack,
            jobs: Jobs::new(),
            book_limiter: Limiter::new(BOOKINGS_PER_HOUR, hour),
            slots_limiter: Limiter::new(SLOT_READS_PER_MINUTE, Duration::from_secs(60)),
            cancel_limiter: Limiter::new(CANCELS_PER_TEN_MINUTES, Duration::from_secs(600)),
            api_limiter: Limiter::new(API_READS_PER_MINUTE, Duration::from_secs(60)),
            hosts_limiter: Limiter::new(HOST_READS_PER_MINUTE, Duration::from_secs(60)),
            index: Asset::new(
                "text/html; charset=utf-8",
                Bytes::from_static(INDEX_HTML.as_bytes()),
            ),
            host_pages,
            js: Asset::new(
                "text/javascript; charset=utf-8",
                Bytes::from_static(APP_JS.as_bytes()),
            ),
            css: Asset::new("text/css; charset=utf-8", Bytes::from(css)),
            headers,
        }))
    }

    /// The owner's busy spans over the offered window, when a calendar is on.
    async fn busy(&self, now: chrono::DateTime<Utc>) -> Vec<(i64, i64)> {
        let to = now + chrono::Duration::days(self.cfg.schedule.days_ahead + 2);
        match (&self.google, &self.caldav) {
            (Some(g), _) => g.busy_cached(now, to).await,
            (None, Some(c)) => c.busy_cached(now, to).await,
            (None, None) => Vec::new(),
        }
    }

    /// The owner's busy spans over one slot, asked of the calendar now (the list above may be a minute
    /// old). A calendar that cannot be asked counts as not busy.
    async fn busy_now(&self, from: chrono::DateTime<Utc>) -> Vec<(i64, i64)> {
        let to = from + chrono::Duration::minutes(self.cfg.minutes);
        let (asked, outcome) = match (&self.google, &self.caldav) {
            (Some(g), _) => (g.busy_fresh(from, to).await, "google_busy_failed"),
            (None, Some(c)) => (c.busy_fresh(from, to).await, "caldav_busy_failed"),
            (None, None) => return Vec::new(),
        };
        asked.unwrap_or_else(|e| {
            tracing::error!(error = %e, outcome, "book");
            Vec::new()
        })
    }

    /// The booking page for this address: the one for the host in `?host=`, if the hosts file has that
    /// host, else the ordinary page.
    fn page_for(&self, uri: &Uri) -> &Asset {
        query_value(uri.query(), "host")
            .and_then(|key| self.host_pages.get(&key))
            .unwrap_or(&self.index)
    }

    /// Forgets clients that have been quiet for a whole window.
    pub fn prune_limiters(&self) {
        for l in [
            &self.book_limiter,
            &self.slots_limiter,
            &self.cancel_limiter,
            &self.api_limiter,
            &self.hosts_limiter,
        ] {
            l.prune();
        }
    }
}

pub fn router(app: Shared) -> Router {
    Router::new()
        .route(
            "/",
            get(
                |State(app): State<Shared>, h: HeaderMap, uri: Uri| async move {
                    app.page_for(&uri).serve(&h)
                },
            ),
        )
        .route(
            "/app.js",
            get(|State(app): State<Shared>, h: HeaderMap| async move { app.js.serve(&h) }),
        )
        .route(
            "/app.css",
            get(|State(app): State<Shared>, h: HeaderMap| async move { app.css.serve(&h) }),
        )
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/config", get(config_handler))
        .route("/api/slots", get(slots_handler))
        .route("/api/book", post(book_handler))
        .route("/api/cancel", post(cancel_handler))
        .route("/api/bookings", get(bookings_handler))
        .route("/api/hosts/{key}", get(host_handler))
        .route("/photos/{file}", get(photo_handler))
        .route("/healthz", get(|| async { "ok" }))
        .layer(tower::limit::ConcurrencyLimitLayer::new(
            app.limits.in_flight,
        ))
        .layer(middleware::from_fn_with_state(app.clone(), http::finish))
        .with_state(app)
}

async fn config_handler(State(app): State<Shared>) -> Response {
    let c = &app.cfg;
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
    .into_response()
}

#[derive(Serialize)]
struct Slots<'a> {
    tz: &'a str,
    minutes: i64,
    days: Vec<Day>,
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
    let days = app.cfg.schedule.open_days(now, &app.store.starts(), &busy);
    Json(Slots {
        tz: app.cfg.tz.name(),
        minutes: app.cfg.minutes,
        days,
    })
    .into_response()
}

fn unavailable() -> Response {
    reply(
        StatusCode::SERVICE_UNAVAILABLE,
        "The booking could not be made.",
    )
}

async fn book_handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let cfg = &app.cfg;
    let body = match read_body(app.limits.body_read, &headers, body).await {
        Ok(b) => b,
        Err((status, why)) => return reply(status, why),
    };
    let Ok(req) = serde_json::from_slice::<booking::Request>(&body) else {
        tracing::info!(outcome = "bad_json", "book");
        return reply(StatusCode::BAD_REQUEST, "The form could not be read.");
    };
    if req.is_bot() {
        tracing::info!(outcome = "honeypot", "book");
        return reply(StatusCode::OK, "Booked.");
    }
    let b = match req.validate(cfg) {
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
    if b.email.parse::<Address>().is_err() {
        return reply(StatusCode::BAD_REQUEST, "Please check the email field.");
    }
    // From here the booking runs to its end on its own task: if the visitor closes the page or the
    // server is told to stop, a slot that has been taken still gets its emails.
    let booking = app.jobs.spawn(book(app.clone(), b));
    booking.await.unwrap_or_else(|_| unavailable())
}

/// Why a slot was not given.
enum Refused {
    Gone,
    AlreadyBooked,
    SiteCeiling,
}

/// Holds the slot, then tells everyone (see `notify::confirm`).
async fn book(app: Shared, mut b: Booking) -> Response {
    let cfg = &app.cfg;
    if !b.phone_call {
        let ends = b.start + chrono::Duration::minutes(cfg.minutes);
        let Ok(links) = cfg.meet.links(ends, cfg.host_label()) else {
            tracing::error!(outcome = "no_random", "book");
            return unavailable();
        };
        (b.meet, b.host_meet) = (links.visitor, links.host);
    }
    let gone = || {
        reply(
            StatusCode::CONFLICT,
            "That time isn't available any more. Please pick another.",
        )
    };
    let now = Utc::now();
    let busy = app.busy(now).await;
    if cfg
        .schedule
        .find(now, b.start, &app.store.starts(), &busy)
        .is_none()
    {
        tracing::info!(outcome = "not_offered", "book");
        return gone();
    }
    let busy_now = app.busy_now(b.start).await;
    let Ok(token) = store::new_token() else {
        tracing::error!(outcome = "no_random", "book");
        return unavailable();
    };
    let start = b.start.timestamp();
    let uid = format!(
        "{}-{}@{}",
        start,
        now.timestamp_nanos_opt().unwrap_or_default(),
        cfg.domain
    );
    // With no email and no calendar there is nowhere to send the phone number or note, so the file keeps
    // them.
    let keep = app.mailer.is_none() && app.google.is_none() && app.caldav.is_none();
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
        // until the emails are out; with nobody to tell there is nothing to finish
        pending: !keep,
        reference: b.reference.clone(),
        host: b.host.clone(),
        ..Booked::default()
    };
    // The slot is decided and written in one step, one booking at a time, so two visitors cannot take
    // the same slot. Only a booking that is safely in the file goes any further.
    let held = app
        .store
        .reserve(booked, now.timestamp(), |list| {
            let starts = store::starts(list);
            if cfg
                .schedule
                .find(now, b.start, &starts, &busy_now)
                .is_none()
            {
                return Err(Refused::Gone);
            }
            if store::has_upcoming(list, &b.email, now.timestamp()) {
                return Err(Refused::AlreadyBooked);
            }
            if cfg.max_bookings_per_hour > 0 && !app.site_limiter.allow(SITE) {
                return Err(Refused::SiteCeiling);
            }
            Ok(())
        })
        .await;
    match held {
        Ok(Ok(())) => {}
        Ok(Err(Refused::Gone)) => {
            tracing::info!(outcome = "taken", "book");
            return gone();
        }
        Ok(Err(Refused::AlreadyBooked)) => {
            tracing::info!(outcome = "already_booked", "book");
            return reply(
                StatusCode::CONFLICT,
                "You already have a call booked. Use the link in its confirmation email to change it.",
            );
        }
        Ok(Err(Refused::SiteCeiling)) => {
            tracing::warn!(outcome = "site_ceiling", "book");
            return reply(
                StatusCode::TOO_MANY_REQUESTS,
                "Booking is very busy right now. Please try again later.",
            );
        }
        Err(e) => {
            tracing::error!(error = %e, outcome = "persist_failed", "book");
            return unavailable();
        }
    }
    if notify::confirm(&app, &mut b, &token, &uid).await.is_err() {
        return unavailable();
    }
    let email = app.mailer.is_some();
    Json(json!({
        "ok": true,
        "message": "Booked.",
        "when": booking::when(b.start, b.zone),
        "how": b.page_line(cfg, email),
        "email": email,
    }))
    .into_response()
}

/// The secret in an `Authorization: Bearer <secret>` header.
fn bearer(header: &str) -> Option<&str> {
    let (scheme, secret) = header.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(secret.trim())
}

/// Compares two secrets in time that does not depend on where they differ (or on their lengths: it is
/// their digests that are compared).
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// The `since` of `/api/bookings` (0 when it is left out); `None` if it is not a whole number.
fn since_of(query: Option<&str>) -> Option<i64> {
    let Some(query) = query else {
        return Some(0);
    };
    let url = reqwest::Url::parse(&format!("http://openslot.invalid/?{query}")).ok()?;
    match url.query_pairs().find(|(k, _)| k == "since") {
        None => Some(0),
        Some((_, v)) => v.parse().ok(),
    }
}

/// The first value of `name` in a query string, decoded.
fn query_value(query: Option<&str>, name: &str) -> Option<String> {
    let url = reqwest::Url::parse(&format!("http://openslot.invalid/?{}", query?)).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// `GET /api/hosts/<key>`: the host's card, for a page that wants to show it. No email address. `404` for
/// a key the hosts file does not have.
async fn host_handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Response {
    if !app.hosts_limiter.allow(client_ip(&app.cfg, &headers, peer)) {
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please wait a moment.",
        );
    }
    match app.cfg.hosts.get(&key) {
        Some(host) => Json(host.card(&app.cfg.public_url)).into_response(),
        None => reply(StatusCode::NOT_FOUND, "There is no such host."),
    }
}

/// A file of `PHOTOS_DIR`, read in one piece (the limit is 2 MB). `None` if it is not there, not a plain
/// file, or too big.
fn read_photo(dir: std::path::PathBuf, name: String) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(dir.join(name)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(hosts::MAX_PHOTO_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= hosts::MAX_PHOTO_BYTES).then_some(bytes)
}

/// `GET /photos/<file>`: a photo from `PHOTOS_DIR`, and nothing else. The name must be a key and one of
/// four extensions, so there is no path to walk out along, no listing, and nothing that is not a photo.
async fn photo_handler(State(app): State<Shared>, Path(file): Path<String>) -> Response {
    let (Some(dir), Some(kind)) = (app.cfg.photos_dir.clone(), hosts::photo_type(&file)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(Some(bytes)) = tokio::task::spawn_blocking(move || read_photo(dir, file)).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, PHOTO_CACHE),
        ],
        Body::from(bytes),
    )
        .into_response()
}

/// One booking as the bookings API tells it. Nothing the visitor typed is in it. `host` is the key of the
/// host whose link they booked from, or `null`.
fn api_row(b: &Booked, minutes: i64) -> serde_json::Value {
    json!({
        "id": b.id,
        "ref": b.reference,
        "starts_at": b.start,
        "ends_at": b.start + minutes * 60,
        "state": if b.canceled { "canceled" } else { "booked" },
        "updated_at": b.updated_at,
        "host": b.host,
    })
}

/// `GET /api/bookings?since=<unix seconds>`, for a client that polls. Off (404) unless `API_TOKEN` is
/// set; then it needs `Authorization: Bearer <API_TOKEN>`, and anything else is a bare 401.
async fn bookings_handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let Some(token) = &app.cfg.api_token else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !app.api_limiter.allow(client_ip(&app.cfg, &headers, peer)) {
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please wait a moment.",
        );
    }
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer);
    if !given.is_some_and(|g| same_secret(token, g)) {
        tracing::info!(outcome = "unauthorized", "bookings");
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let Some(since) = since_of(uri.query()) else {
        return reply(
            StatusCode::BAD_REQUEST,
            "since must be a whole number of Unix seconds.",
        );
    };
    let (rows, more) = app.store.changed_since(since, store::API_PAGE);
    let minutes = app.cfg.minutes;
    let mut answer =
        json!({ "bookings": rows.iter().map(|b| api_row(b, minutes)).collect::<Vec<_>>() });
    if more {
        answer["more"] = json!(true);
    }
    Json(answer).into_response()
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
    let body = match read_body(app.limits.body_read, &headers, body).await {
        Ok(b) => b,
        Err((status, why)) => return reply(status, why),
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
    if !req.confirm {
        return match app.store.by_token(&req.token, Utc::now().timestamp()) {
            Some(b) => Json(json!({ "ok": true, "when": when(cfg, &b) })).into_response(),
            None => no_such_call(),
        };
    }
    // Like a booking, a cancellation that has freed the slot goes on to tell both sides whatever
    // happens to this request.
    let cancelling = app.jobs.spawn(cancel(app.clone(), req.token));
    cancelling.await.unwrap_or_else(|_| not_cancelled())
}

/// The time of a stored call, in the visitor's zone.
fn when(cfg: &Config, b: &Booked) -> String {
    booking::when(b.at(), b.tz(cfg.tz))
}

fn no_such_call() -> Response {
    reply(
        StatusCode::NOT_FOUND,
        "This link doesn't match an upcoming call. It may already be cancelled.",
    )
}

fn not_cancelled() -> Response {
    reply(
        StatusCode::SERVICE_UNAVAILABLE,
        "The call could not be cancelled. Please try again.",
    )
}

async fn cancel(app: Shared, token: String) -> Response {
    let b = match app.store.cancel(&token, Utc::now().timestamp()).await {
        Ok(Some(b)) => b,
        Ok(None) => {
            tracing::info!(outcome = "unknown", "cancel");
            return no_such_call();
        }
        Err(e) => {
            tracing::error!(error = %e, outcome = "persist_failed", "cancel");
            return not_cancelled();
        }
    };
    tracing::info!(outcome = "cancelled", "cancel");
    notify::cancelled(&app, &b).await;
    Json(json!({ "ok": true, "message": "Cancelled.", "when": when(&app.cfg, &b) })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::MAX_BODY;
    use crate::testutil::{TempDir, app, open_starts, sample_hosts, send, send_raw};
    use serde_json::Value;

    fn visit(start: &str, email: &str) -> Value {
        json!({"start": start, "name": "A", "email": email, "mode": "video", "zone": "UTC"})
    }

    fn site(dir: &TempDir, extra: &[(&str, &str)]) -> Router {
        router(app(dir, extra, None, Limits::default()))
    }

    #[test]
    fn button_text_stays_readable_on_any_accent() {
        assert_eq!(ink_for("#2563eb"), "#ffffff");
        assert_eq!(ink_for("#ffd60a"), "#111827");
        assert_eq!(ink_for("#000000"), "#ffffff");
    }

    #[tokio::test]
    async fn the_whole_flow_without_email() {
        let dir = TempDir::new("flow");
        let app = site(&dir, &[]);
        let ip = "203.0.113.20";
        let (st, _, cfg) = send(&app, "GET", "/api/config", ip, &[], Value::Null).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            (
                cfg["email"].clone(),
                cfg["tz"].clone(),
                cfg["minutes"].clone()
            ),
            (json!(false), json!("Europe/London"), json!(30))
        );
        let (_, _, slots) = send(&app, "GET", "/api/slots", ip, &[], Value::Null).await;
        assert_eq!(
            (slots["tz"].clone(), slots["minutes"].clone()),
            (json!("Europe/London"), json!(30))
        );
        let all = open_starts(&app).await;
        let (first, second) = (all[0].clone(), all[1].clone());
        let book = |start: &str, email: &str| json!({"start": start, "name": "Ada", "email": email, "mode": "phone", "phone": "5550100199", "note": "hello", "zone": "Asia/Tokyo"});
        // book
        let (st, _, r) = send(
            &app,
            "POST",
            "/api/book",
            ip,
            &[],
            book(&first, "ada@example.com"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(r["email"], json!(false));
        assert!(r["when"].as_str().unwrap().contains("JST"));
        assert!(r["how"].as_str().unwrap().contains("will call you"));
        // the same slot again is a conflict; so is a time that was never offered; so is a second call by the same address
        for (start, email) in [
            (first.as_str(), "bob@example.com"),
            ("2030-01-01T03:07:00Z", "bob@example.com"),
            (second.as_str(), "ada@example.com"),
        ] {
            let (st, ..) = send(&app, "POST", "/api/book", ip, &[], book(start, email)).await;
            assert_eq!(st, StatusCode::CONFLICT, "{start} {email}");
        }
        // the slot is gone from the list
        assert!(!open_starts(&app).await.contains(&first));
        // a bad field names itself; a honeypot looks like success and books nothing
        let (st, _, r) = send(
            &app,
            "POST",
            "/api/book",
            "203.0.113.21",
            &[],
            json!({"start": second, "name": "", "email": "x@y.co", "mode": "video"}),
        )
        .await;
        assert_eq!(
            (st, r["message"].as_str().unwrap()),
            (StatusCode::BAD_REQUEST, "Please check the name field.")
        );
        let mut bot = book(&second, "bot@example.com");
        bot["website"] = json!("http://spam.example");
        let (st, ..) = send(&app, "POST", "/api/book", "203.0.113.22", &[], bot).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            open_starts(&app).await.contains(&second),
            "the honeypot booked nothing"
        );
        // with no email and no Google, the file keeps the phone number and note for the owner
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert!(
            saved.contains("5550100199")
                && saved.contains("\"note\":\"hello\"")
                && saved.contains("Asia/Tokyo")
        );
        let token = serde_json::from_str::<Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        // cancel: the preview changes nothing, a wrong token finds nothing, the confirmation frees the slot
        let (st, _, r) = send(
            &app,
            "POST",
            "/api/cancel",
            ip,
            &[],
            json!({"token": token}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(r["when"].as_str().unwrap().contains("JST"));
        assert!(!open_starts(&app).await.contains(&first));
        let (st, ..) = send(
            &app,
            "POST",
            "/api/cancel",
            ip,
            &[],
            json!({"token": "0".repeat(32), "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let confirm = json!({"token": token, "confirm": true});
        let (st, _, r) = send(&app, "POST", "/api/cancel", ip, &[], confirm.clone()).await;
        assert_eq!(
            (st, r["message"].as_str().unwrap()),
            (StatusCode::OK, "Cancelled.")
        );
        assert!(open_starts(&app).await.contains(&first));
        let (st, ..) = send(&app, "POST", "/api/cancel", ip, &[], confirm).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_booking_that_cannot_be_written_is_refused_and_the_slot_stays_open() {
        let dir = TempDir::new("disk");
        let app = site(&dir, &[]);
        let all = open_starts(&app).await;
        let (st, ..) = send(
            &app,
            "POST",
            "/api/book",
            "203.0.113.24",
            &[],
            visit(&all[0], "first@example.com"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        let token = serde_json::from_str::<Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        // the disk stops taking writes (a folder sits where the temporary file goes)
        let in_the_way = dir.file().with_extension("json.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        let (st, _, r) = send(
            &app,
            "POST",
            "/api/book",
            "203.0.113.25",
            &[],
            visit(&all[1], "second@example.com"),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{r}");
        assert_eq!(r["ok"], json!(false));
        assert!(
            open_starts(&app).await.contains(&all[1]),
            "nobody was told they are booked, so the slot is still on offer"
        );
        // a cancellation that cannot be written is refused too, and the call stays booked
        let confirm = json!({"token": token, "confirm": true});
        let (st, ..) = send(
            &app,
            "POST",
            "/api/cancel",
            "203.0.113.25",
            &[],
            confirm.clone(),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!open_starts(&app).await.contains(&all[0]));
        // once the disk is back, both work
        std::fs::remove_dir(&in_the_way).unwrap();
        let (st, ..) = send(
            &app,
            "POST",
            "/api/book",
            "203.0.113.25",
            &[],
            visit(&all[1], "second@example.com"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, ..) = send(&app, "POST", "/api/cancel", "203.0.113.25", &[], confirm).await;
        assert_eq!(st, StatusCode::OK);
        // the cancelled call stays as a marker; the second booking is the only live one
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert_eq!(saved.matches("\"start\"").count(), 2);
        assert_eq!(saved.matches("\"canceled\":true").count(), 1);
        assert_eq!(saved.matches("second@example.com").count(), 1);
        assert!(!saved.contains("first@example.com"));
    }

    #[tokio::test]
    async fn booking_is_rate_limited_and_the_body_is_capped() {
        let dir = TempDir::new("limits");
        let app = site(&dir, &[]);
        let start = open_starts(&app).await[0].clone();
        let mut codes = Vec::new();
        for i in 0..BOOKINGS_PER_HOUR + 1 {
            let body = visit(&start, &format!("p{i}@b.co"));
            let (st, ..) = send(&app, "POST", "/api/book", "203.0.113.31", &[], body).await;
            codes.push(st.as_u16());
        }
        assert_eq!(codes[0], 200);
        assert!(
            codes[1..BOOKINGS_PER_HOUR].iter().all(|c| *c == 409),
            "{codes:?}"
        );
        assert_eq!(*codes.last().unwrap(), 429, "{codes:?}");
        // another address is not affected
        let (st, ..) = send(
            &app,
            "POST",
            "/api/book",
            "203.0.113.32",
            &[],
            json!({"start": "x", "name": "A", "email": "a@b.co"}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // slot reads and cancel attempts are limited too
        let mut last = StatusCode::OK;
        for _ in 0..SLOT_READS_PER_MINUTE + 1 {
            last = send(&app, "GET", "/api/slots", "203.0.113.33", &[], Value::Null)
                .await
                .0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
        for _ in 0..CANCELS_PER_TEN_MINUTES + 1 {
            let body = json!({"token": "x"});
            last = send(&app, "POST", "/api/cancel", "203.0.113.34", &[], body)
                .await
                .0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
        // an oversize body is refused before it is read
        let big =
            json!({"start": start, "name": "A", "email": "a@b.co", "note": "x".repeat(MAX_BODY)});
        let (st, ..) = send(&app, "POST", "/api/book", "203.0.113.35", &[], big).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn page_files_headers_and_cors() {
        let dir = TempDir::new("page");
        let app = site(
            &dir,
            &[
                ("ACCENT_COLOR", "#ff0066"),
                ("CORS_ORIGINS", "https://site.example"),
            ],
        );
        let get = async |uri: &str, headers: &[(&str, &str)]| {
            send_raw(&app, "GET", uri, "203.0.113.40", headers, Body::empty()).await
        };
        let (st, h, html) = get("/", &[]).await;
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
        let (_, h, css) = get("/app.css", &[]).await;
        assert!(
            css.starts_with(":root{--accent:#ff0066;--accent-ink:#ffffff}"),
            "{}",
            &css[..60]
        );
        assert_eq!(h["content-type"], "text/css; charset=utf-8");
        let (_, _, js) = get("/app.js", &[]).await;
        assert!(js.contains("/api/slots"));
        // cross-origin reads work only for the listed site
        let from = |origin| [("origin", origin)];
        let (_, h, _) = get("/api/config", &from("https://site.example")).await;
        assert_eq!(h["access-control-allow-origin"], "https://site.example");
        let (_, h, _) = get("/api/config", &from("https://evil.example")).await;
        assert!(h.get("access-control-allow-origin").is_none());
        let (_, h, _) = get("/", &from("https://site.example")).await;
        assert!(
            h.get("access-control-allow-origin").is_none(),
            "only the API is opened"
        );
        let (st, h, _) = send_raw(
            &app,
            "OPTIONS",
            "/api/book",
            "203.0.113.40",
            &[
                ("origin", "https://site.example"),
                ("access-control-request-method", "POST"),
            ],
            Body::empty(),
        )
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        assert_eq!(h["access-control-allow-origin"], "https://site.example");
        let (st, _, body) = get("/healthz", &[]).await;
        assert_eq!((st, body.as_str()), (StatusCode::OK, "ok"));
    }

    #[tokio::test]
    async fn a_browser_that_has_a_page_file_is_not_sent_it_again() {
        let dir = TempDir::new("etag");
        let app = site(&dir, &[]);
        for uri in ["/", "/app.js", "/app.css"] {
            let (st, h, body) =
                send_raw(&app, "GET", uri, "203.0.113.41", &[], Body::empty()).await;
            assert_eq!(st, StatusCode::OK);
            assert!(!body.is_empty());
            let etag = h["etag"].to_str().unwrap().to_owned();
            assert!(etag.starts_with('"') && etag.len() == 26, "{etag}");
            // the same copy, also as one of several and in its weak form: not modified, and no body
            let weak = format!("\"other\", W/{etag}");
            for known in [etag.as_str(), weak.as_str()] {
                let asked = [("if-none-match", known)];
                let (st, h, body) =
                    send_raw(&app, "GET", uri, "203.0.113.41", &asked, Body::empty()).await;
                assert_eq!(st, StatusCode::NOT_MODIFIED, "{uri} {known}");
                assert!(body.is_empty());
                assert_eq!(h["etag"], etag.as_str());
                assert_eq!(h["x-content-type-options"], "nosniff");
            }
            // an older copy gets the new file
            let asked = [("if-none-match", "\"an-older-copy\"")];
            let (st, _, body) =
                send_raw(&app, "GET", uri, "203.0.113.41", &asked, Body::empty()).await;
            assert_eq!(st, StatusCode::OK);
            assert!(!body.is_empty());
        }
        // a different accent colour is a different stylesheet
        let other = TempDir::new("etag2");
        let app2 = site(&other, &[("ACCENT_COLOR", "#ff0066")]);
        let tag = async |app: &Router| {
            send_raw(app, "GET", "/app.css", "203.0.113.41", &[], Body::empty())
                .await
                .1["etag"]
                .clone()
        };
        assert_ne!(tag(&app).await, tag(&app2).await);
    }

    #[tokio::test]
    async fn a_forged_header_from_a_stranger_does_not_buy_a_fresh_bucket() {
        let dir = TempDir::new("forged");
        let router = site(&dir, &[("TRUSTED_PROXY_HEADER", "x-forwarded-for")]);
        let start = open_starts(&router).await[0].clone();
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
    }

    #[tokio::test]
    async fn the_site_wide_ceiling_stops_new_bookings_for_everyone() {
        let dir = TempDir::new("ceiling");
        let router = site(&dir, &[("MAX_BOOKINGS_PER_HOUR", "2")]);
        let all = open_starts(&router).await;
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
        // and 0 turns it off
        let dir = TempDir::new("ceiling-off");
        let router = site(&dir, &[("MAX_BOOKINGS_PER_HOUR", "0")]);
        let all = open_starts(&router).await;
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
    }

    #[tokio::test]
    async fn the_same_inbox_cannot_hold_many_calls_and_quoted_addresses_are_refused() {
        let dir = TempDir::new("inbox");
        let router = site(&dir, &[]);
        let all = open_starts(&router).await;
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
    }

    #[tokio::test]
    async fn two_visitors_racing_for_one_slot_get_one_booking() {
        for _ in 0..5 {
            let dir = TempDir::new("race");
            let router = site(&dir, &[]);
            let start = open_starts(&router).await[0].clone();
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
            let saved = std::fs::read_to_string(dir.file()).unwrap();
            assert_eq!(saved.matches("\"start\"").count(), 1);
        }
    }

    const API_TOKEN: &str = "an-example-api-token-of-32-chars!!";

    /// One read of the bookings API with the right token: the status and the text of the answer.
    async fn poll(api: &Router, query: &str) -> (StatusCode, String) {
        let auth = format!("Bearer {API_TOKEN}");
        let (st, _, text) = send_raw(
            api,
            "GET",
            &format!("/api/bookings{query}"),
            "203.0.113.90",
            &[("authorization", &auth)],
            Body::empty(),
        )
        .await;
        (st, text)
    }

    fn rows(text: &str) -> Vec<Value> {
        serde_json::from_str::<Value>(text).unwrap()["bookings"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn the_bookings_api_is_off_without_a_token_and_answers_only_the_right_one() {
        // no API_TOKEN: the route is not there, whatever is sent
        let dir = TempDir::new("api-off");
        let off = site(&dir, &[]);
        let auth = format!("Bearer {API_TOKEN}");
        let (st, _, body) = send_raw(
            &off,
            "GET",
            "/api/bookings",
            "203.0.113.91",
            &[("authorization", &auth)],
            Body::empty(),
        )
        .await;
        assert_eq!((st, body.as_str()), (StatusCode::NOT_FOUND, ""));

        let dir = TempDir::new("api-on");
        let api = site(&dir, &[("API_TOKEN", API_TOKEN)]);
        let too_long = format!("Bearer {API_TOKEN}x");
        let prefix = format!("Bearer {}", &API_TOKEN[..API_TOKEN.len() - 1]);
        let wrong_scheme = format!("Basic {API_TOKEN}");
        for (what, header) in [
            ("no header", None),
            (
                "a wrong token",
                Some("Bearer a-completely-different-token-32-chars"),
            ),
            ("the token without a scheme", Some(API_TOKEN)),
            ("another scheme", Some(wrong_scheme.as_str())),
            ("the token and one more character", Some(too_long.as_str())),
            ("all but the last character", Some(prefix.as_str())),
            ("nothing after Bearer", Some("Bearer ")),
        ] {
            let sent: Vec<(&str, &str)> =
                header.map(|h| ("authorization", h)).into_iter().collect();
            let (st, h, body) = send_raw(
                &api,
                "GET",
                "/api/bookings?since=0",
                "203.0.113.92",
                &sent,
                Body::empty(),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{what}");
            assert!(body.is_empty(), "{what}: {body}");
            assert_eq!(h["www-authenticate"], "Bearer", "{what}");
            assert_eq!(h["cache-control"], "no-store", "{what}");
        }
        // the right token (any case for the scheme) is answered
        let (st, text) = poll(&api, "?since=0").await;
        assert_eq!((st, text.as_str()), (StatusCode::OK, r#"{"bookings":[]}"#));
        let lower = format!("bearer {API_TOKEN}");
        let (st, ..) = send_raw(
            &api,
            "GET",
            "/api/bookings",
            "203.0.113.93",
            &[("authorization", &lower)],
            Body::empty(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        // a bad `since` is a 400 for someone who may ask, and only for them
        for bad in [
            "?since=abc",
            "?since=1.5",
            "?since=",
            "?since=99999999999999999999",
        ] {
            assert_eq!(poll(&api, bad).await.0, StatusCode::BAD_REQUEST, "{bad}");
        }
        // it is limited like the other reads
        let mut last = StatusCode::OK;
        for _ in 0..API_READS_PER_MINUTE + 1 {
            last = poll(&api, "").await.0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn the_bookings_api_reports_each_call_by_when_it_changed_with_no_visitor_details() {
        let dir = TempDir::new("api-flow");
        let api = site(&dir, &[("API_TOKEN", API_TOKEN)]);
        let all = open_starts(&api).await;
        let book = |n: usize, name: &str, email: &str, reference: Value| {
            let mut body = json!({"start": all[n], "name": name, "email": email, "mode": "video", "zone": "UTC"});
            body["ref"] = reference;
            body
        };
        let ip = |n: u8| format!("203.0.113.{}", 100 + n);
        let (st, _, answer) = send(
            &api,
            "POST",
            "/api/book",
            &ip(0),
            &[],
            book(0, "Ada Lovelace", "ada@example.com", json!("campaign:42")),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{answer}");
        assert!(
            !answer.to_string().contains("campaign"),
            "the visitor is not shown it"
        );

        let (st, text) = poll(&api, "?since=0").await;
        assert_eq!(st, StatusCode::OK);
        for private in ["ada@example.com", "Ada", "Lovelace"] {
            assert!(!text.contains(private), "{private} is in {text}");
        }
        let first = rows(&text);
        assert_eq!(first.len(), 1);
        let one = &first[0];
        let start = chrono::DateTime::parse_from_rfc3339(all[0].as_str())
            .unwrap()
            .timestamp();
        assert_eq!(one["id"].as_str().unwrap().len(), 32);
        assert_eq!(
            (
                &one["ref"],
                &one["starts_at"],
                &one["ends_at"],
                &one["state"]
            ),
            (
                &json!("campaign:42"),
                &json!(start),
                &json!(start + 1800),
                &json!("booked")
            )
        );
        let (id, booked_at) = (one["id"].clone(), one["updated_at"].as_i64().unwrap());
        assert!(booked_at > 1_700_000_000);
        let mut keys: Vec<&str> = one
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "ends_at",
                "host",
                "id",
                "ref",
                "starts_at",
                "state",
                "updated_at"
            ]
        );
        assert_eq!(one["host"], Value::Null, "no host link, no host");
        assert!(
            serde_json::from_str::<Value>(&text)
                .unwrap()
                .get("more")
                .is_none()
        );

        // `since` leaves out what the client has already seen
        assert!(rows(&poll(&api, &format!("?since={booked_at}")).await.1).is_empty());
        assert_eq!(
            rows(&poll(&api, &format!("?since={}", booked_at - 1)).await.1).len(),
            1
        );
        assert_eq!(
            rows(&poll(&api, "").await.1).len(),
            1,
            "no since is since 0"
        );

        // a reference that does not fit is left out and the booking still goes through
        let refs = [json!("bad ref"), json!(5), json!("x".repeat(201))];
        for (i, r) in refs.into_iter().enumerate() {
            let (st, ..) = send(
                &api,
                "POST",
                "/api/book",
                &ip(i as u8 + 1),
                &[],
                book(i + 1, "Bob", &format!("bob{i}@example.com"), r),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{i}");
        }
        let listed = rows(&poll(&api, "?since=0").await.1);
        assert_eq!(listed.len(), 4);
        assert_eq!(
            listed.iter().map(|r| r["ref"].clone()).collect::<Vec<_>>(),
            [json!("campaign:42"), Value::Null, Value::Null, Value::Null]
        );
        let stamps: Vec<i64> = listed
            .iter()
            .map(|r| r["updated_at"].as_i64().unwrap())
            .collect();
        assert!(
            stamps.windows(2).all(|w| w[0] < w[1]),
            "oldest first, each change with a stamp of its own: {stamps:?}"
        );

        // the visitor cancels: the same id comes back as canceled, with its reference, and later
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert!(saved.contains(r#""ref":"campaign:42""#));
        let token = serde_json::from_str::<Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let seen = *stamps.last().unwrap();
        let (st, ..) = send(
            &api,
            "POST",
            "/api/cancel",
            &ip(9),
            &[],
            json!({"token": token, "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, text) = poll(&api, &format!("?since={seen}")).await;
        let changed = rows(&text);
        assert_eq!(changed.len(), 1, "only the cancellation is new: {text}");
        assert_eq!(
            (&changed[0]["id"], &changed[0]["state"], &changed[0]["ref"]),
            (&id, &json!("canceled"), &json!("campaign:42"))
        );
        assert_eq!(changed[0]["starts_at"], json!(start));
        assert!(changed[0]["updated_at"].as_i64().unwrap() > seen);
        for private in ["ada@example.com", "Lovelace"] {
            assert!(
                !text.contains(private)
                    && !std::fs::read_to_string(dir.file())
                        .unwrap()
                        .contains(private)
            );
        }
        // and its time is on offer again
        assert!(open_starts(&api).await.contains(&all[0]));
    }

    /// A site with the two sample hosts and their photos folder, and the bookings API on.
    fn host_site(dir: &TempDir) -> Router {
        let s = sample_hosts(dir);
        site(
            dir,
            &[
                ("HOSTS_FILE", s.hosts.as_str()),
                ("PHOTOS_DIR", s.photos.as_str()),
                ("API_TOKEN", API_TOKEN),
                ("PUBLIC_URL", "https://book.example.com"),
            ],
        )
    }

    #[tokio::test]
    async fn a_hosts_link_gets_its_own_title_and_any_other_key_gets_the_ordinary_page() {
        let dir = TempDir::new("host-page");
        let router = host_site(&dir);
        let get = async |uri: &str| {
            send_raw(&router, "GET", uri, "203.0.113.130", &[], Body::empty()).await
        };
        let (st, h, ordinary) = get("/").await;
        assert_eq!(st, StatusCode::OK);
        assert!(ordinary.contains("<title>Book a time</title>"));
        let (st, host_headers, alex) = get("/?host=alex").await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            alex.contains("<title>Book a call with Alex Example</title>"),
            "{alex}"
        );
        assert!(alex.contains("og:description\" content=\"Happy to talk it through.\""));
        assert!(alex.contains("og:image\" content=\"https://book.example.com/photos/alex.jpg\""));
        assert!(alex.contains("/app.js") && !alex.contains("<script>"));
        assert_ne!(host_headers["etag"], h["etag"]);
        // a reference alongside it changes nothing about the page
        assert_eq!(get("/?ref=spring-42&host=alex").await.2, alex);
        // a host with only a name has a title and no picture in its preview
        let (_, _, sam) = get("/?host=sam").await;
        assert!(sam.contains("<title>Book a call with Sam Sample</title>"));
        assert!(!sam.contains("og:image"));
        // anything else is today's page, byte for byte
        for odd in [
            "/?host=nobody",
            "/?host=Alex",
            "/?host=",
            "/?host",
            "/?host=alex%00",
            "/?host=%3Cscript%3E",
            "/?other=alex",
        ] {
            let (st, h2, body) = get(odd).await;
            assert_eq!(st, StatusCode::OK, "{odd}");
            assert_eq!(body, ordinary, "{odd}");
            assert_eq!(h2["etag"], h["etag"], "{odd}");
        }
        // with no hosts file at all a host key is just ignored
        let bare_dir = TempDir::new("host-page-bare");
        let bare = site(&bare_dir, &[]);
        let (st, _, body) = send_raw(
            &bare,
            "GET",
            "/?host=alex",
            "203.0.113.130",
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!((st, body), (StatusCode::OK, ordinary));
    }

    #[tokio::test]
    async fn the_host_card_is_public_has_no_email_and_knows_only_the_listed_keys() {
        let dir = TempDir::new("host-card");
        let router = host_site(&dir);
        let ask = async |key: &str| {
            send_raw(
                &router,
                "GET",
                &format!("/api/hosts/{key}"),
                "203.0.113.132",
                &[],
                Body::empty(),
            )
            .await
        };
        let (st, h, text) = ask("alex").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({
                "key": "alex",
                "name": "Alex Example",
                "title": "Growth lead",
                "intro": "Happy to talk it through.",
                "photo_url": "https://book.example.com/photos/alex.jpg"
            })
        );
        assert_eq!(h["cache-control"], "no-store");
        assert!(!text.contains("alex@example.com") && !text.contains("email"));
        // what is not given is null, so a caller can rely on all five names being there
        let (_, _, text) = ask("sam").await;
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"key": "sam", "name": "Sam Sample", "title": null, "intro": null, "photo_url": null})
        );
        for unknown in ["nobody", "Alex", "alex%20", "..%2f..%2fetc", "%00"] {
            assert_eq!(ask(unknown).await.0, StatusCode::NOT_FOUND, "{unknown}");
        }
        // with no hosts file the address is a 404 too
        let bare_dir = TempDir::new("host-card-bare");
        let bare = site(&bare_dir, &[]);
        let (st, ..) = send_raw(
            &bare,
            "GET",
            "/api/hosts/alex",
            "203.0.113.132",
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        // reads are limited like the others
        let mut last = StatusCode::OK;
        for _ in 0..HOST_READS_PER_MINUTE + 1 {
            last = ask("alex").await.0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn photos_are_served_by_their_plain_name_and_nothing_else_is() {
        let dir = TempDir::new("photos");
        let router = host_site(&dir);
        let photos = dir.path().join("photos");
        std::fs::write(photos.join("a-1.png"), b"png-bytes").unwrap();
        std::fs::write(photos.join("b.webp"), b"webp-bytes").unwrap();
        std::fs::write(photos.join("c.jpeg"), b"jpeg-bytes").unwrap();
        // things that must never come out: a file beside the folder, other kinds of file, odd names
        std::fs::write(dir.path().join("secret.jpg"), b"TOP-SECRET").unwrap();
        std::fs::write(photos.join("notes.txt"), b"TOP-SECRET").unwrap();
        std::fs::write(photos.join("Upper.jpg"), b"TOP-SECRET").unwrap();
        std::fs::write(photos.join("two.dots.jpg"), b"TOP-SECRET").unwrap();
        std::fs::create_dir(photos.join("folder.jpg")).unwrap();
        let big = std::fs::File::create(photos.join("big.jpg")).unwrap();
        big.set_len(hosts::MAX_PHOTO_BYTES + 1).unwrap();
        drop(big);
        let fine = std::fs::File::create(photos.join("edge.jpg")).unwrap();
        fine.set_len(hosts::MAX_PHOTO_BYTES).unwrap();
        drop(fine);
        let get = async |path: &str| {
            send_raw(&router, "GET", path, "203.0.113.133", &[], Body::empty()).await
        };
        for (name, kind, body) in [
            ("alex.jpg", "image/jpeg", "alex-photo-bytes"),
            ("a-1.png", "image/png", "png-bytes"),
            ("b.webp", "image/webp", "webp-bytes"),
            ("c.jpeg", "image/jpeg", "jpeg-bytes"),
        ] {
            let (st, h, text) = get(&format!("/photos/{name}")).await;
            assert_eq!(st, StatusCode::OK, "{name}");
            assert_eq!(h["content-type"], kind, "{name}");
            assert_eq!(h["cache-control"], "public, max-age=86400", "{name}");
            assert_eq!(h["x-content-type-options"], "nosniff");
            assert_eq!(text, body, "{name}");
        }
        // the biggest allowed photo is read whole, one byte more is not read at all
        assert_eq!(
            read_photo(photos.clone(), "edge.jpg".into()).map(|b| b.len() as u64),
            Some(hosts::MAX_PHOTO_BYTES)
        );
        assert!(read_photo(photos.clone(), "big.jpg".into()).is_none());
        for refused in [
            "/photos/big.jpg",
            "/photos/folder.jpg",
            "/photos/missing.jpg",
            "/photos/notes.txt",
            "/photos/Upper.jpg",
            "/photos/ALEX.JPG",
            "/photos/two.dots.jpg",
            "/photos/alex.jpg.exe",
            "/photos/",
            "/photos",
            "/photos/..%2fsecret.jpg",
            "/photos/..%2Fsecret.jpg",
            "/photos/%2e%2e%2fsecret.jpg",
            "/photos/%2e%2e/secret.jpg",
            "/photos/../secret.jpg",
            "/photos/..%5csecret.jpg",
            "/photos/photos%2falex.jpg",
            "/photos/alex.jpg%00.png",
            "/photos/alex.jpg/",
        ] {
            let (st, h, text) = get(refused).await;
            assert_eq!(st, StatusCode::NOT_FOUND, "{refused}");
            assert!(!text.contains("TOP-SECRET"), "{refused}");
            assert!(!h.contains_key("access-control-allow-origin"));
        }
        // only a GET; and with no PHOTOS_DIR set there is nothing to serve
        let (st, ..) = send_raw(
            &router,
            "POST",
            "/photos/alex.jpg",
            "203.0.113.133",
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
        let bare_dir = TempDir::new("photos-bare");
        std::fs::create_dir_all(bare_dir.path().join("photos")).unwrap();
        std::fs::write(bare_dir.path().join("photos").join("alex.jpg"), b"x").unwrap();
        let bare = site(&bare_dir, &[]);
        let (st, ..) = send_raw(
            &bare,
            "GET",
            "/photos/alex.jpg",
            "203.0.113.133",
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_booking_from_a_hosts_link_keeps_the_host_and_any_other_key_is_left_out() {
        let dir = TempDir::new("host-book");
        let router = host_site(&dir);
        let all = open_starts(&router).await;
        let cases = [
            ("a listed key", Some(json!("alex"))),
            ("an unlisted key", Some(json!("nobody"))),
            ("a number", Some(json!(5))),
            ("another case", Some(json!("ALEX"))),
            ("a list", Some(json!(["alex"]))),
            ("no key", None),
        ];
        for (i, (what, host)) in cases.iter().enumerate() {
            let mut body = json!({"start": all[i], "name": "Ada", "email": format!("ada{i}@example.com"),
                                  "mode": "video", "zone": "UTC"});
            if let Some(h) = host {
                body["host"] = h.clone();
            }
            let from = format!("203.0.113.{}", 140 + i);
            let (st, _, answer) = send(&router, "POST", "/api/book", &from, &[], body).await;
            // a key that does not fit never refuses a booking
            assert_eq!(st, StatusCode::OK, "{what}: {answer}");
            let how = answer["how"].as_str().unwrap();
            // the visitor is told who the call is with: the host they chose, else the site's own name
            let who = if i == 0 {
                "Alex Example"
            } else {
                "My business"
            };
            assert!(how.starts_with(who), "{what}: {how}");
        }
        let (st, text) = poll(&router, "?since=0").await;
        assert_eq!(st, StatusCode::OK);
        let listed = rows(&text);
        assert_eq!(listed.len(), cases.len());
        assert_eq!(
            listed.iter().map(|r| r["host"].clone()).collect::<Vec<_>>(),
            [
                json!("alex"),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null
            ]
        );
        // it is stored with the booking, and only the key is
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert_eq!(saved.matches("\"host\":\"alex\"").count(), 1, "{saved}");
        assert!(!saved.contains("nobody") && !saved.contains("Alex Example"));
        // a cancelled call still says whose it was
        let token = serde_json::from_str::<Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let seen = listed.last().unwrap()["updated_at"].as_i64().unwrap();
        let (st, ..) = send(
            &router,
            "POST",
            "/api/cancel",
            "203.0.113.150",
            &[],
            json!({"token": token, "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, text) = poll(&router, &format!("?since={seen}")).await;
        let changed = rows(&text);
        assert_eq!(changed.len(), 1, "{text}");
        assert_eq!(
            (&changed[0]["state"], &changed[0]["host"]),
            (&json!("canceled"), &json!("alex"))
        );
        assert!(!text.contains("ada0@example.com") && !text.contains("Alex Example"));
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert_eq!(saved.matches("\"host\":\"alex\"").count(), 1);
    }
}
