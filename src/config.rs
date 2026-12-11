//! Everything the owner can set, read once at start from environment variables.
//!
//! A bad value stops the program with a message that names the variable. Nothing here prints a secret.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use axum::http::HeaderName;
use chrono::Duration;
use chrono_tz::Tz;
use lettre::message::Mailbox;

use crate::hosts::{self, Host, Hosts};
use crate::meet::{self, Meet};
use crate::schedule::{self, Schedule};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Modes {
    pub video: bool,
    pub phone: bool,
}

impl Modes {
    pub fn names(self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.video {
            v.push("video");
        }
        if self.phone {
            v.push("phone");
        }
        v
    }
}

pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
    pub from: Mailbox,
    pub to: Mailbox,
}

pub struct GoogleCfg {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub calendar: String,
}

pub struct CalDavCfg {
    /// The calendar collection, ending in `/`.
    pub url: String,
    pub user: String,
    pub password: String,
}

/// One calendar's address: `https://` (plain `http://` only for this machine), no login, query or
/// fragment in it. Comes back ending in `/`.
fn parse_caldav_url(v: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(v).map_err(|_| {
        format!("{v:?} is not a web address, try https://mail.example.com/dav/cal/you/default/")
    })?;
    let Some(host) = u.host_str() else {
        return Err("must start with https://".to_owned());
    };
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    match u.scheme() {
        "https" => {}
        "http" if local => {}
        _ => return Err("must start with https:// (the password is sent to it)".to_owned()),
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(
            "put the login in CALDAV_USER and CALDAV_PASSWORD, not in the address".to_owned(),
        );
    }
    if u.query().is_some() || u.fragment().is_some() {
        return Err("must be the plain address of one calendar, with no ? or # part".to_owned());
    }
    if u.path() == "/" {
        return Err(
            "must be the address of one calendar, not of the server, such as https://mail.example.com/dav/cal/you/default/"
                .to_owned(),
        );
    }
    let mut url = u.to_string();
    if !url.ends_with('/') {
        url.push('/');
    }
    Ok(url)
}

pub struct Config {
    pub business: String,
    pub host: Option<String>,
    pub event: String,
    pub minutes: i64,
    pub tz: Tz,
    /// No trailing slash.
    pub public_url: String,
    /// The host part of `PUBLIC_URL`, used in invite UIDs.
    pub domain: String,
    pub modes: Modes,
    pub schedule: Schedule,
    pub book_file: PathBuf,
    /// `MEET_URL` and, for signed passes, the `MEET_JWT_*` settings.
    pub meet: Meet,
    pub smtp: Option<Smtp>,
    pub google: Option<GoogleCfg>,
    pub caldav: Option<CalDavCfg>,
    pub bind: SocketAddr,
    /// `#rrggbb`, lower case.
    pub accent: String,
    pub logo_url: String,
    /// `HIDE_CREDIT`: leave the small "openslot" link off the page.
    pub hide_credit: bool,
    /// The scheme and host of `LOGO_URL`, for the content security policy.
    pub logo_origin: String,
    pub trusted_header: Option<HeaderName>,
    /// Extra peers (besides loopback and private addresses) allowed to set `TRUSTED_PROXY_HEADER`.
    pub trusted_proxies: Vec<Cidr>,
    /// Most new bookings per hour, all visitors together. 0 = no ceiling.
    pub max_bookings_per_hour: usize,
    pub frame_ancestors: String,
    pub cors: Vec<String>,
    pub reminder_hours: i64,
    /// `SLACK_WEBHOOK_URL`: where to post a notice of each booking and cancellation. A secret.
    pub slack_webhook: Option<String>,
    /// `API_TOKEN`: the secret a polling client sends to read `/api/bookings`. A secret. Unset, the
    /// route does not exist.
    pub api_token: Option<String>,
    /// `HOSTS_FILE`: the people a link can name with `?host=<key>`. Empty when unset.
    pub hosts: Hosts,
    /// `PHOTOS_DIR`: the folder `/photos/<file>` is served from.
    pub photos_dir: Option<PathBuf>,
}

/// The Slack incoming webhook address: `https://hooks.slack.com/...`. The address is a secret, so no
/// error here repeats it.
fn parse_slack_webhook(v: &str) -> Result<String, String> {
    let bad = || "must be the https://hooks.slack.com/... address Slack gave you".to_owned();
    if !v.starts_with("https://hooks.slack.com/")
        || v.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(bad());
    }
    let u = reqwest::Url::parse(v).map_err(|_| bad())?;
    if u.scheme() != "https"
        || u.host_str() != Some("hooks.slack.com")
        || u.port().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.path().len() < 2
    {
        return Err(bad());
    }
    Ok(v.to_owned())
}

/// The bookings API token: long enough to be a secret, and plain enough to travel in a header.
fn parse_api_token(v: &str) -> Result<String, String> {
    if v.chars().count() < 32 {
        return Err("too short, use at least 32 characters (a long random value)".to_owned());
    }
    if v.chars().any(|c| !c.is_ascii_graphic()) {
        return Err("use only visible letters, digits and symbols, with no spaces".to_owned());
    }
    Ok(v.to_owned())
}

/// A network such as `10.0.0.0/8` or `fd00::/8`; a bare address is a network of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let (a, b) = match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(u32::from(a)), u128::from(u32::from(b))),
            (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b)),
            _ => return false,
        };
        let bits = if self.addr.is_ipv4() { 32 } else { 128 };
        let shift = bits - u32::from(self.prefix);
        shift >= 128 || (a >> shift) == (b >> shift)
    }
}

fn parse_cidrs(spec: &str) -> Result<Vec<Cidr>, String> {
    spec.split([',', ' '])
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| {
            let bad = || format!("{c:?} is not an address or network like 10.0.0.0/8");
            let (a, p) = c.split_once('/').map_or((c, None), |(a, p)| (a, Some(p)));
            let addr: IpAddr = a.parse().map_err(|_| bad())?;
            let max: u8 = if addr.is_ipv4() { 32 } else { 128 };
            let prefix = match p {
                None => max,
                Some(p) => p.parse::<u8>().map_err(|_| bad())?,
            };
            if prefix > max {
                return Err(bad());
            }
            Ok(Cidr { addr, prefix })
        })
        .collect()
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The trimmed value of `key`, or `None` if it is unset or blank.
fn get(l: Lookup, key: &str) -> Option<String> {
    l(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn named<T>(key: &str, r: Result<T, String>) -> Result<T, String> {
    r.map_err(|e| format!("{key}: {e}"))
}

fn int(l: Lookup, key: &str, default: i64, min: i64, max: i64) -> Result<i64, String> {
    let Some(v) = get(l, key) else {
        return Ok(default);
    };
    let n: i64 = v
        .parse()
        .map_err(|_| format!("{key}: {v:?} is not a whole number"))?;
    if !(min..=max).contains(&n) {
        return Err(format!("{key}: {n} is outside {min} to {max}"));
    }
    Ok(n)
}

fn parse_modes(spec: &str) -> Result<Modes, String> {
    let mut m = Modes {
        video: false,
        phone: false,
    };
    for part in spec
        .split([',', ' '])
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        match part.to_ascii_lowercase().as_str() {
            "video" => m.video = true,
            "phone" => m.phone = true,
            other => return Err(format!("{other:?} is not video or phone")),
        }
    }
    if !m.video && !m.phone {
        return Err("needs video, phone, or both".to_owned());
    }
    Ok(m)
}

/// `#2563eb` or `#26e`, returned as `#rrggbb`.
fn parse_color(s: &str) -> Result<String, String> {
    let hex = s
        .strip_prefix('#')
        .ok_or("must start with # and be a hex colour such as #2563eb")?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("must be a hex colour such as #2563eb".to_owned());
    }
    match hex.len() {
        6 => Ok(format!("#{}", hex.to_ascii_lowercase())),
        3 => Ok(format!(
            "#{}",
            hex.chars()
                .flat_map(|c| [c, c])
                .collect::<String>()
                .to_ascii_lowercase()
        )),
        _ => Err("must be a hex colour such as #2563eb".to_owned()),
    }
}

/// An `http(s)://host[:port]` origin and nothing more.
fn check_origin(s: &str) -> Result<(), String> {
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .ok_or_else(|| format!("{s:?} must start with http:// or https://"))?;
    let ok = !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{s:?} must be just a scheme, host and optional port, like https://example.com"
        ))
    }
}

pub fn parse_cors(spec: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for o in spec
        .split([',', ' '])
        .map(str::trim)
        .filter(|o| !o.is_empty())
    {
        check_origin(o.trim_end_matches('/'))?;
        out.push(o.trim_end_matches('/').to_ascii_lowercase());
    }
    Ok(out)
}

/// A space-separated list for the CSP `frame-ancestors` directive.
pub fn parse_frame_ancestors(spec: &str) -> Result<String, String> {
    // Some env-file readers strip the quotes, so `none` and `self` are accepted bare.
    let tokens: Vec<&str> = spec
        .split_whitespace()
        .map(|t| match t {
            "none" => "'none'",
            "self" => "'self'",
            other => other,
        })
        .collect();
    if tokens.is_empty() {
        return Ok("'none'".to_owned());
    }
    for t in &tokens {
        if matches!(*t, "'none'" | "'self'") {
            continue;
        }
        let rest = t
            .strip_prefix("https://")
            .or_else(|| t.strip_prefix("http://"))
            .ok_or_else(|| {
                format!("{t:?} must be 'none', 'self' or an origin like https://example.com")
            })?;
        let host = rest.strip_prefix("*.").unwrap_or(rest);
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
        {
            return Err(format!(
                "{t:?} must be 'none', 'self' or an origin like https://example.com"
            ));
        }
    }
    if tokens.contains(&"'none'") && tokens.len() > 1 {
        return Err("'none' cannot be combined with other values".to_owned());
    }
    Ok(tokens.join(" "))
}

/// Scheme and host of an absolute http(s) URL, such as `https://img.example.com`.
fn url_origin(s: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(s).map_err(|_| format!("{s:?} is not a web address"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err("must start with http:// or https://".to_owned());
    }
    Ok(u.origin().ascii_serialization())
}

impl Config {
    /// Reads the process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    pub fn from_lookup(l: Lookup) -> Result<Self, String> {
        let business = get(l, "BUSINESS_NAME").unwrap_or_else(|| "My business".to_owned());
        let host = get(l, "HOST_NAME");
        let minutes = int(l, "SLOT_MINUTES", 30, 15, 240)?;
        let event = get(l, "EVENT_NAME").unwrap_or_else(|| format!("{minutes}-minute call"));
        for (key, v) in [
            ("BUSINESS_NAME", Some(&business)),
            ("HOST_NAME", host.as_ref()),
            ("EVENT_NAME", Some(&event)),
        ] {
            if let Some(v) = v
                && (v.chars().count() > 80 || v.chars().any(char::is_control))
            {
                return Err(format!("{key}: must be one line of at most 80 characters"));
            }
        }
        let tz: Tz = match get(l, "TIMEZONE") {
            None => chrono_tz::UTC,
            Some(v) => v.parse().map_err(|_| format!("TIMEZONE: {v:?} is not an IANA time zone name such as America/New_York or Europe/London"))?,
        };

        let public_url = get(l, "PUBLIC_URL").unwrap_or_else(|| "http://localhost:8080".to_owned());
        let parsed = reqwest::Url::parse(&public_url).map_err(|_| {
            format!("PUBLIC_URL: {public_url:?} is not a web address, try https://book.example.com")
        })?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("PUBLIC_URL: must start with http:// or https://".to_owned());
        }
        if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(
                "PUBLIC_URL: use the address with no path, like https://book.example.com"
                    .to_owned(),
            );
        }
        let domain = parsed.host_str().unwrap_or("localhost").to_owned();
        let public_url = public_url.trim_end_matches('/').to_owned();

        let modes = named(
            "MODES",
            parse_modes(&get(l, "MODES").unwrap_or_else(|| "video,phone".to_owned())),
        )?;
        let schedule = Schedule {
            windows: named(
                "BOOK_HOURS",
                schedule::parse_hours(
                    &get(l, "BOOK_HOURS").unwrap_or_else(|| "mon-fri 09:00-17:00".to_owned()),
                ),
            )?,
            blocks: named(
                "BOOK_BLOCK",
                schedule::parse_blocks(&get(l, "BOOK_BLOCK").unwrap_or_default()),
            )?,
            days_ahead: int(l, "BOOK_DAYS", 21, 1, 365)?,
            notice: Duration::hours(int(l, "BOOK_NOTICE_HOURS", 12, 0, 24 * 30)?),
            tz,
            slot_minutes: minutes,
            buffer_minutes: int(l, "BUFFER_MINUTES", 0, 0, 240)?,
            max_per_day: int(l, "MAX_PER_DAY", 0, 0, 1000)? as usize,
        };
        let book_file =
            PathBuf::from(get(l, "BOOK_FILE").unwrap_or_else(|| "/data/bookings.json".to_owned()));
        let meet_url = get(l, "MEET_URL").unwrap_or_default();
        if !meet_url.is_empty()
            && (!meet_url.starts_with("https://")
                || meet_url
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control()))
        {
            return Err("MEET_URL: must be one web address starting with https://".to_owned());
        }
        // `{room}` once, after the server's name, and no other braces
        let room_at = meet_url.find(meet::ROOM);
        let in_path = room_at.is_none_or(|at| meet_url["https://".len()..at].contains('/'));
        if meet_url.replacen(meet::ROOM, "", 1).contains(['{', '}']) || !in_path {
            return Err(
                "MEET_URL: {room} goes once, after the server's name, as in https://meet.example.com/{room}"
                    .to_owned(),
            );
        }
        let meet_jwt = match get(l, "MEET_JWT_SECRET") {
            None => None,
            Some(_) if room_at.is_none() => {
                return Err(
                    "MEET_JWT_SECRET: needs {room} in MEET_URL, because each pass opens one room"
                        .to_owned(),
                );
            }
            Some(secret) if secret.len() < 16 => {
                return Err("MEET_JWT_SECRET: too short, use at least 16 characters".to_owned());
            }
            Some(secret) => Some(meet::Jwt {
                secret,
                issuer: get(l, "MEET_JWT_ISSUER").ok_or(
                    "MEET_JWT_ISSUER: required with MEET_JWT_SECRET (the app id your video server expects)",
                )?,
                audience: get(l, "MEET_JWT_AUDIENCE").unwrap_or_else(|| "jitsi".to_owned()),
                subject: get(l, "MEET_JWT_SUBJECT").unwrap_or_else(|| "*".to_owned()),
            }),
        };
        let meet = Meet {
            url: meet_url,
            jwt: meet_jwt,
        };

        let smtp = if get(l, "SMTP_HOST").is_some() {
            let host = get(l, "SMTP_HOST").unwrap_or_default();
            let port = int(l, "SMTP_PORT", 587, 1, 65535)? as u16;
            let auth = match (get(l, "SMTP_USER"), get(l, "SMTP_PASS")) {
                (Some(u), Some(p)) => Some((u, p)),
                (None, None) => None,
                (Some(_), None) => return Err("SMTP_PASS: is not set (SMTP_USER is)".to_owned()),
                (None, Some(_)) => return Err("SMTP_USER: is not set (SMTP_PASS is)".to_owned()),
            };
            let mailbox = |key: &str| -> Result<Mailbox, String> {
                let v = get(l, key)
                    .ok_or_else(|| format!("{key}: is not set (needed once SMTP_HOST is set)"))?;
                v.parse()
                    .map_err(|_| format!("{key}: {v:?} is not an email address"))
            };
            let mut from = mailbox("MAIL_FROM")?;
            let to = mailbox("MAIL_TO")?;
            if from.name.is_none() {
                from.name = Some(business.clone());
            }
            Some(Smtp {
                host,
                port,
                auth,
                from,
                to,
            })
        } else {
            for key in [
                "SMTP_PORT",
                "SMTP_USER",
                "SMTP_PASS",
                "MAIL_FROM",
                "MAIL_TO",
            ] {
                if get(l, key).is_some() {
                    return Err(format!(
                        "{key}: is set but SMTP_HOST is not, so email would stay off"
                    ));
                }
            }
            None
        };

        let google_keys = [
            "GOOGLE_CLIENT_ID",
            "GOOGLE_CLIENT_SECRET",
            "GOOGLE_REFRESH_TOKEN",
        ];
        let google = if google_keys.iter().any(|k| get(l, k).is_some()) {
            let need = |k: &str| {
                get(l, k).ok_or_else(|| {
                    format!(
                        "{k}: is not set (Google needs all three of {})",
                        google_keys.join(", ")
                    )
                })
            };
            Some(GoogleCfg {
                client_id: need("GOOGLE_CLIENT_ID")?,
                client_secret: need("GOOGLE_CLIENT_SECRET")?,
                refresh_token: need("GOOGLE_REFRESH_TOKEN")?,
                calendar: get(l, "GOOGLE_CALENDAR").unwrap_or_else(|| "primary".to_owned()),
            })
        } else {
            None
        };

        let caldav_keys = ["CALDAV_URL", "CALDAV_USER", "CALDAV_PASSWORD"];
        let caldav = if caldav_keys.iter().any(|k| get(l, k).is_some()) {
            if google.is_some() {
                return Err(
                    "CALDAV_URL: Google Calendar is also set; use one calendar, not both"
                        .to_owned(),
                );
            }
            let need = |k: &str| {
                get(l, k).ok_or_else(|| {
                    format!(
                        "{k}: is not set (a CalDAV calendar needs all three of {})",
                        caldav_keys.join(", ")
                    )
                })
            };
            Some(CalDavCfg {
                url: named("CALDAV_URL", parse_caldav_url(&need("CALDAV_URL")?))?,
                user: need("CALDAV_USER")?,
                password: need("CALDAV_PASSWORD")?,
            })
        } else {
            None
        };

        let bind = match get(l, "BIND") {
            None => SocketAddr::from(([0, 0, 0, 0], 8080)),
            Some(v) => v
                .parse()
                .map_err(|_| format!("BIND: {v:?} is not host:port, like 0.0.0.0:8080"))?,
        };
        let accent = named(
            "ACCENT_COLOR",
            parse_color(&get(l, "ACCENT_COLOR").unwrap_or_else(|| "#2563eb".to_owned())),
        )?;
        let logo_url = get(l, "LOGO_URL").unwrap_or_default();
        let hide_credit = match get(l, "HIDE_CREDIT")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "0" | "false" | "no" => false,
            "1" | "true" | "yes" => true,
            _ => return Err("HIDE_CREDIT: use true or false".to_owned()),
        };
        let logo_origin = if logo_url.is_empty() {
            String::new()
        } else {
            if logo_url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>'))
            {
                return Err("LOGO_URL: must be one plain web address".to_owned());
            }
            named("LOGO_URL", url_origin(&logo_url))?
        };
        let trusted_header = match get(l, "TRUSTED_PROXY_HEADER") {
            None => None,
            Some(v) => Some(
                HeaderName::from_bytes(v.to_ascii_lowercase().as_bytes()).map_err(|_| {
                    format!("TRUSTED_PROXY_HEADER: {v:?} is not a header name, try x-real-ip")
                })?,
            ),
        };
        let trusted_proxies = named(
            "TRUSTED_PROXIES",
            parse_cidrs(&get(l, "TRUSTED_PROXIES").unwrap_or_default()),
        )?;
        let max_bookings_per_hour = int(l, "MAX_BOOKINGS_PER_HOUR", 20, 0, 10_000)? as usize;
        let frame_ancestors = named(
            "FRAME_ANCESTORS",
            parse_frame_ancestors(&get(l, "FRAME_ANCESTORS").unwrap_or_default()),
        )?;
        let cors = named(
            "CORS_ORIGINS",
            parse_cors(&get(l, "CORS_ORIGINS").unwrap_or_default()),
        )?;
        let reminder_hours = int(l, "REMINDER_HOURS", 24, 0, 24 * 7)?;
        let slack_webhook = get(l, "SLACK_WEBHOOK_URL")
            .map(|v| named("SLACK_WEBHOOK_URL", parse_slack_webhook(&v)))
            .transpose()?;
        let api_token = get(l, "API_TOKEN")
            .map(|v| named("API_TOKEN", parse_api_token(&v)))
            .transpose()?;
        let photos_dir = match get(l, "PHOTOS_DIR") {
            None => None,
            Some(v) => {
                let dir = PathBuf::from(v);
                if !dir.is_dir() {
                    return Err(format!("PHOTOS_DIR: {} is not a folder", dir.display()));
                }
                Some(dir)
            }
        };
        let hosts = match get(l, "HOSTS_FILE") {
            None => Hosts::default(),
            Some(v) => named(
                "HOSTS_FILE",
                hosts::load(&PathBuf::from(v), photos_dir.as_deref()),
            )?,
        };

        Ok(Config {
            business,
            host,
            event,
            minutes,
            tz,
            public_url,
            domain,
            modes,
            schedule,
            book_file,
            meet,
            smtp,
            google,
            caldav,
            bind,
            accent,
            logo_url,
            hide_credit,
            logo_origin,
            trusted_header,
            trusted_proxies,
            max_bookings_per_hour,
            frame_ancestors,
            cors,
            reminder_hours,
            slack_webhook,
            api_token,
            hosts,
            photos_dir,
        })
    }

    /// The name shown as the person taking the call.
    pub fn host_label(&self) -> &str {
        self.host.as_deref().unwrap_or(&self.business)
    }

    /// The host a link named, if the list has one under that key.
    pub fn host_for(&self, key: Option<&str>) -> Option<&Host> {
        self.hosts.get(key?)
    }

    /// Who the call is with, in words the visitor reads: the named host, else `host_label`.
    pub fn speaker(&self, key: Option<&str>) -> &str {
        self.host_for(key).map_or(self.host_label(), |h| &h.name)
    }

    pub fn cancel_url(&self, token: &str) -> String {
        format!("{}/?cancel={token}", self.public_url)
    }

    /// The `Content-Security-Policy` header value: the page needs only its own script, style and
    /// (optionally) one logo origin; `frame-ancestors` says who may embed it.
    pub fn csp(&self) -> String {
        let logo = if self.logo_origin.is_empty() {
            String::new()
        } else {
            format!(" {}", self.logo_origin)
        };
        format!(
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:{logo}; connect-src 'self'; \
             form-action 'self'; base-uri 'none'; object-src 'none'; frame-ancestors {}",
            self.frame_ancestors
        )
    }

    /// `X-Frame-Options` for old browsers, or `None` when embedding is allowed (it cannot list sites).
    pub fn x_frame_options(&self) -> Option<&'static str> {
        match self.frame_ancestors.as_str() {
            "'none'" => Some("DENY"),
            "'self'" => Some("SAMEORIGIN"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, sample_hosts, try_config as cfg};

    fn err(pairs: &[(&str, &str)]) -> String {
        match cfg(pairs) {
            Err(e) => e,
            Ok(_) => panic!("expected an error for {pairs:?}"),
        }
    }

    #[test]
    fn a_video_link_is_one_address_or_a_pattern_with_optional_passes() {
        assert_eq!(cfg(&[]).unwrap().meet, Meet::default());
        let standing = cfg(&[("MEET_URL", "https://meet.example.com/abc")]).unwrap();
        assert!(!standing.meet.per_call() && standing.meet.jwt.is_none());
        let pattern = cfg(&[("MEET_URL", "https://meet.example.com/acme-{room}")]).unwrap();
        assert!(pattern.meet.per_call() && pattern.meet.jwt.is_none());
        let signed = cfg(&[
            ("MEET_URL", "https://meet.example.com/{room}"),
            ("MEET_JWT_SECRET", "an-example-signing-key"),
            ("MEET_JWT_ISSUER", "acme"),
        ])
        .unwrap();
        let jwt = signed.meet.jwt.unwrap();
        assert_eq!(
            (
                jwt.issuer.as_str(),
                jwt.audience.as_str(),
                jwt.subject.as_str()
            ),
            ("acme", "jitsi", "*")
        );
    }

    #[test]
    fn hosts_and_photos_are_read_at_start_and_a_bad_one_names_its_setting_and_entry() {
        let dir = TempDir::new("config-hosts");
        let s = sample_hosts(&dir);
        let c = cfg(&[
            ("HOST_NAME", "Sam"),
            ("HOSTS_FILE", s.hosts.as_str()),
            ("PHOTOS_DIR", s.photos.as_str()),
        ])
        .unwrap();
        assert_eq!(c.hosts.len(), 2);
        assert_eq!(
            c.photos_dir.as_deref(),
            Some(std::path::Path::new(&s.photos))
        );
        // who the call is with: the named host, else the one in the settings
        assert_eq!(c.speaker(Some("alex")), "Alex Example");
        assert_eq!(c.speaker(Some("nobody")), "Sam");
        assert_eq!(c.speaker(None), "Sam");
        assert!(c.host_for(Some("sam")).is_some() && c.host_for(None).is_none());
        // neither set: nothing changes
        let c = cfg(&[]).unwrap();
        assert!(c.hosts.is_empty() && c.photos_dir.is_none());
        // a folder of photos with no list is fine
        assert!(
            cfg(&[("PHOTOS_DIR", s.photos.as_str())])
                .unwrap()
                .photos_dir
                .is_some()
        );
        // the problems stop the start, each naming the setting
        let e = err(&[("HOSTS_FILE", "/no/such/hosts.json")]);
        assert!(e.starts_with("HOSTS_FILE: cannot read"), "{e}");
        let e = err(&[("PHOTOS_DIR", "/no/such/folder")]);
        assert!(
            e.starts_with("PHOTOS_DIR: ") && e.contains("is not a folder"),
            "{e}"
        );
        let e = err(&[("PHOTOS_DIR", s.hosts.as_str())]);
        assert!(e.starts_with("PHOTOS_DIR: "), "{e}");
        let e = err(&[("HOSTS_FILE", s.hosts.as_str())]);
        assert!(
            e.starts_with("HOSTS_FILE: host 1 (\"alex\"): photo \"alex.jpg\" needs PHOTOS_DIR"),
            "{e}"
        );
        let broken = dir.path().join("broken.json");
        std::fs::write(
            &broken,
            r#"[{"key":"alex","name":"Alex"},{"key":"bob"},{"key":"cy","name":"Cy"}]"#,
        )
        .unwrap();
        let e = err(&[("HOSTS_FILE", broken.to_str().unwrap())]);
        assert_eq!(e, "HOSTS_FILE: host 2 (\"bob\"): name is missing");
        std::fs::write(&broken, "not json").unwrap();
        let e = err(&[("HOSTS_FILE", broken.to_str().unwrap())]);
        assert!(e.starts_with("HOSTS_FILE: is not valid JSON"), "{e}");
    }

    #[test]
    fn defaults_work_with_nothing_set() {
        let c = cfg(&[]).unwrap();
        assert_eq!(
            (c.business.as_str(), c.event.as_str(), c.minutes),
            ("My business", "30-minute call", 30)
        );
        assert_eq!(
            (c.tz, c.public_url.as_str(), c.domain.as_str()),
            (chrono_tz::UTC, "http://localhost:8080", "localhost")
        );
        assert!(c.modes.video && c.modes.phone && c.smtp.is_none() && c.google.is_none());
        assert_eq!(
            (
                c.reminder_hours,
                c.schedule.buffer_minutes,
                c.schedule.max_per_day
            ),
            (24, 0, 0)
        );
        assert_eq!(c.host_label(), "My business");
        assert_eq!(c.accent, "#2563eb");
        assert!(c.trusted_header.is_none() && c.cors.is_empty());
        assert_eq!(c.frame_ancestors, "'none'");
        assert_eq!(c.cancel_url("abc"), "http://localhost:8080/?cancel=abc");
    }

    #[test]
    fn values_are_used() {
        let c = cfg(&[
            ("BUSINESS_NAME", "Acme Co"),
            ("HOST_NAME", "Sam"),
            ("SLOT_MINUTES", "45"),
            ("TIMEZONE", "Europe/London"),
            ("PUBLIC_URL", "https://book.example.com/"),
            ("MODES", "phone"),
            ("ACCENT_COLOR", "#ABC"),
            ("TRUSTED_PROXY_HEADER", "X-Real-IP"),
        ])
        .unwrap();
        assert_eq!(
            (c.host_label(), c.event.as_str(), c.minutes),
            ("Sam", "45-minute call", 45)
        );
        assert_eq!(c.public_url, "https://book.example.com");
        assert_eq!(c.domain, "book.example.com");
        assert_eq!(c.modes.names(), ["phone"]);
        assert_eq!(c.accent, "#aabbcc");
        assert_eq!(c.trusted_header.unwrap().as_str(), "x-real-ip");
        assert_eq!(c.tz.name(), "Europe/London");
    }

    #[test]
    fn bad_values_name_the_variable() {
        for (pairs, var) in [
            (vec![("SLOT_MINUTES", "5")], "SLOT_MINUTES"),
            (vec![("SLOT_MINUTES", "241")], "SLOT_MINUTES"),
            (vec![("SLOT_MINUTES", "half")], "SLOT_MINUTES"),
            (vec![("TIMEZONE", "Mars/Base")], "TIMEZONE"),
            (vec![("MODES", "fax")], "MODES"),
            (vec![("MODES", " , ")], "MODES"),
            (vec![("BOOK_HOURS", "mon-fri 17:00-09:00")], "BOOK_HOURS"),
            (vec![("BOOK_BLOCK", "tomorrow")], "BOOK_BLOCK"),
            (vec![("BOOK_DAYS", "0")], "BOOK_DAYS"),
            (vec![("BOOK_NOTICE_HOURS", "-1")], "BOOK_NOTICE_HOURS"),
            (vec![("BUFFER_MINUTES", "999")], "BUFFER_MINUTES"),
            (vec![("MAX_PER_DAY", "x")], "MAX_PER_DAY"),
            (vec![("REMINDER_HOURS", "9999")], "REMINDER_HOURS"),
            (vec![("PUBLIC_URL", "book.example.com")], "PUBLIC_URL"),
            (
                vec![("PUBLIC_URL", "https://example.com/booking")],
                "PUBLIC_URL",
            ),
            (vec![("ACCENT_COLOR", "blue")], "ACCENT_COLOR"),
            (vec![("ACCENT_COLOR", "#12345")], "ACCENT_COLOR"),
            (vec![("LOGO_URL", "javascript:alert(1)")], "LOGO_URL"),
            (
                vec![("LOGO_URL", "https://x.example/a.png\"onerror=1")],
                "LOGO_URL",
            ),
            (vec![("MEET_URL", "http://meet.example")], "MEET_URL"),
            (
                vec![("MEET_URL", "https://{room}.example.com/")],
                "MEET_URL",
            ),
            (
                vec![("MEET_URL", "https://meet.example.com/{room}/{room}")],
                "MEET_URL",
            ),
            (
                vec![("MEET_URL", "https://meet.example.com/{name}")],
                "MEET_URL",
            ),
            (
                vec![
                    ("MEET_URL", "https://meet.example.com/abc"),
                    ("MEET_JWT_SECRET", "an-example-signing-key"),
                    ("MEET_JWT_ISSUER", "acme"),
                ],
                "MEET_JWT_SECRET",
            ),
            (
                vec![
                    ("MEET_URL", "https://meet.example.com/{room}"),
                    ("MEET_JWT_SECRET", "short"),
                    ("MEET_JWT_ISSUER", "acme"),
                ],
                "MEET_JWT_SECRET",
            ),
            (
                vec![
                    ("MEET_URL", "https://meet.example.com/{room}"),
                    ("MEET_JWT_SECRET", "an-example-signing-key"),
                ],
                "MEET_JWT_ISSUER",
            ),
            (vec![("BIND", "everywhere")], "BIND"),
            (
                vec![("TRUSTED_PROXY_HEADER", "not a header")],
                "TRUSTED_PROXY_HEADER",
            ),
            (vec![("FRAME_ANCESTORS", "example.com")], "FRAME_ANCESTORS"),
            (
                vec![("FRAME_ANCESTORS", "https://a.example; script-src *")],
                "FRAME_ANCESTORS",
            ),
            (vec![("CORS_ORIGINS", "*")], "CORS_ORIGINS"),
            (vec![("BUSINESS_NAME", "a\nb")], "BUSINESS_NAME"),
        ] {
            let e = err(&pairs);
            assert!(e.starts_with(&format!("{var}:")), "{pairs:?} -> {e}");
        }
    }

    #[test]
    fn email_settings_are_all_or_nothing() {
        // MAIL_TO without a host would leave email silently off
        assert!(err(&[("MAIL_TO", "me@example.com")]).starts_with("MAIL_TO:"));
        // a host without addresses
        assert!(err(&[("SMTP_HOST", "smtp.example.com")]).starts_with("MAIL_FROM:"));
        assert!(
            err(&[
                ("SMTP_HOST", "smtp.example.com"),
                ("MAIL_FROM", "a@example.com")
            ])
            .starts_with("MAIL_TO:")
        );
        assert!(
            err(&[
                ("SMTP_HOST", "h"),
                ("MAIL_FROM", "a@example.com"),
                ("MAIL_TO", "b@example.com"),
                ("SMTP_USER", "u")
            ])
            .starts_with("SMTP_PASS:")
        );
        assert!(
            err(&[
                ("SMTP_HOST", "h"),
                ("MAIL_FROM", "nope"),
                ("MAIL_TO", "b@example.com")
            ])
            .starts_with("MAIL_FROM:")
        );
        assert!(
            err(&[
                ("SMTP_HOST", "h"),
                ("SMTP_PORT", "mail"),
                ("MAIL_FROM", "a@example.com"),
                ("MAIL_TO", "b@example.com")
            ])
            .starts_with("SMTP_PORT:")
        );
        let c = cfg(&[
            ("SMTP_HOST", "h"),
            ("SMTP_USER", "u"),
            ("SMTP_PASS", "p"),
            ("MAIL_FROM", "a@example.com"),
            ("MAIL_TO", "b@example.com"),
            ("BUSINESS_NAME", "Acme"),
        ])
        .unwrap();
        let s = c.smtp.unwrap();
        assert_eq!(s.port, 587);
        assert_eq!(s.from.name.as_deref(), Some("Acme"));
        // an authenticated relay is optional: a local relay needs no login
        assert!(
            cfg(&[
                ("SMTP_HOST", "localhost"),
                ("SMTP_PORT", "25"),
                ("MAIL_FROM", "a@example.com"),
                ("MAIL_TO", "b@example.com")
            ])
            .unwrap()
            .smtp
            .unwrap()
            .auth
            .is_none()
        );
    }

    #[test]
    fn google_needs_all_three() {
        let e = err(&[("GOOGLE_CLIENT_ID", "x")]);
        assert!(
            e.starts_with("GOOGLE_CLIENT_SECRET:") && e.contains("GOOGLE_REFRESH_TOKEN"),
            "{e}"
        );
        let c = cfg(&[
            ("GOOGLE_CLIENT_ID", "a"),
            ("GOOGLE_CLIENT_SECRET", "b"),
            ("GOOGLE_REFRESH_TOKEN", "c"),
        ])
        .unwrap();
        assert_eq!(c.google.unwrap().calendar, "primary");
    }

    #[test]
    fn a_caldav_calendar_needs_all_three_and_a_safe_address() {
        let on = [
            ("CALDAV_URL", "https://mail.example.com/dav/cal/sam/default"),
            ("CALDAV_USER", "sam"),
            ("CALDAV_PASSWORD", "p"),
        ];
        let c = cfg(&on).unwrap().caldav.unwrap();
        assert_eq!(c.url, "https://mail.example.com/dav/cal/sam/default/");
        assert_eq!(c.user, "sam");
        assert!(cfg(&[]).unwrap().caldav.is_none());
        let e = err(&[("CALDAV_USER", "sam")]);
        assert!(
            e.starts_with("CALDAV_URL:") && e.contains("CALDAV_PASSWORD"),
            "{e}"
        );
        assert!(err(&on[..2]).starts_with("CALDAV_PASSWORD:"));
        // the password is never sent in the clear, except to this machine
        for bad in [
            "http://mail.example.com/dav/cal/sam/default/",
            "ftp://mail.example.com/cal/",
            "mail.example.com/cal/",
            "https://sam:p@mail.example.com/cal/",
            "https://mail.example.com/cal/?x=1",
            "https://mail.example.com/",
            "https://mail.example.com",
        ] {
            let e = err(&[("CALDAV_URL", bad), on[1], on[2]]);
            assert!(e.starts_with("CALDAV_URL:"), "{bad} -> {e}");
            assert!(!e.contains("sam:p"), "{e}");
        }
        let local = cfg(&[
            ("CALDAV_URL", "http://127.0.0.1:5232/sam/cal/"),
            on[1],
            on[2],
        ])
        .unwrap();
        assert_eq!(local.caldav.unwrap().url, "http://127.0.0.1:5232/sam/cal/");
        // one calendar, not two
        let both = [
            on[0],
            on[1],
            on[2],
            ("GOOGLE_CLIENT_ID", "a"),
            ("GOOGLE_CLIENT_SECRET", "b"),
            ("GOOGLE_REFRESH_TOKEN", "c"),
        ];
        assert!(err(&both).contains("not both"));
    }

    #[test]
    fn frame_ancestors_and_csp_headers() {
        let c = cfg(&[]).unwrap();
        assert!(c.csp().ends_with("frame-ancestors 'none'"));
        assert_eq!(c.x_frame_options(), Some("DENY"));
        assert!(
            c.csp().contains("script-src 'self';")
                && !c.csp().contains("unsafe-inline")
                && c.csp().contains("default-src 'self'")
        );
        // an allow-list drops X-Frame-Options and lands in the CSP
        let c = cfg(&[(
            "FRAME_ANCESTORS",
            "https://www.example.com https://*.example.org",
        )])
        .unwrap();
        assert!(
            c.csp()
                .ends_with("frame-ancestors https://www.example.com https://*.example.org")
        );
        assert_eq!(c.x_frame_options(), None);
        assert!(
            cfg(&[("FRAME_ANCESTORS", "none")])
                .unwrap()
                .csp()
                .ends_with("frame-ancestors 'none'")
        );
        assert_eq!(
            cfg(&[("FRAME_ANCESTORS", "'self'")])
                .unwrap()
                .x_frame_options(),
            Some("SAMEORIGIN")
        );
        assert!(
            err(&[("FRAME_ANCESTORS", "'none' https://a.example")]).starts_with("FRAME_ANCESTORS:")
        );
        // a logo from another site is allowed as an image source and nothing else
        let c = cfg(&[("LOGO_URL", "https://cdn.example.com/logo.png")]).unwrap();
        assert!(
            c.csp()
                .contains("img-src 'self' data: https://cdn.example.com;")
        );
        assert!(!c.csp().contains("logo.png"));
    }

    #[test]
    fn cors_origins_are_parsed_strictly() {
        assert_eq!(
            parse_cors("https://a.example, http://localhost:3000/").unwrap(),
            ["https://a.example", "http://localhost:3000"]
        );
        assert!(parse_cors("https://a.example/path").is_err());
        assert!(parse_cors("a.example").is_err());
    }

    #[test]
    fn the_slack_webhook_is_slacks_and_never_repeated_in_an_error() {
        let good = "https://hooks.slack.com/services/T000/B000/not-a-real-secret";
        assert_eq!(
            cfg(&[("SLACK_WEBHOOK_URL", good)])
                .unwrap()
                .slack_webhook
                .as_deref(),
            Some(good)
        );
        assert!(cfg(&[]).unwrap().slack_webhook.is_none());
        assert!(
            cfg(&[("SLACK_WEBHOOK_URL", "  ")])
                .unwrap()
                .slack_webhook
                .is_none()
        );
        for bad in [
            "http://hooks.slack.com/services/T000/B000/not-a-real-secret",
            "https://hooks.example.com/services/T000/B000/not-a-real-secret",
            "https://hooks.slack.com.example.com/services/T000/B000/not-a-real-secret",
            "https://hooks.slack.com@example.com/services/T000/B000/not-a-real-secret",
            "https://hooks.slack.com/",
            "https://hooks.slack.com/services/a b",
            "not-a-web-address-with-a-not-a-real-secret",
        ] {
            let e = err(&[("SLACK_WEBHOOK_URL", bad)]);
            assert!(e.starts_with("SLACK_WEBHOOK_URL: "), "{e}");
            assert!(
                !e.contains("not-a-real-secret"),
                "the error repeats the secret: {e}"
            );
        }
    }

    #[test]
    fn the_api_token_is_long_and_plain_and_never_repeated_in_an_error() {
        let good = "a-made-up-token-that-is-32-chars-long!";
        assert!(good.len() >= 32);
        assert_eq!(
            cfg(&[("API_TOKEN", good)]).unwrap().api_token.as_deref(),
            Some(good)
        );
        assert!(cfg(&[]).unwrap().api_token.is_none());
        let short = "a-made-up-short-token";
        let e = err(&[("API_TOKEN", short)]);
        assert!(e.starts_with("API_TOKEN: too short"), "{e}");
        assert!(!e.contains(short), "{e}");
        // exactly 31 characters is still too short, 32 is enough
        assert!(cfg(&[("API_TOKEN", &"x".repeat(31))]).is_err());
        assert!(cfg(&[("API_TOKEN", &"x".repeat(32))]).is_ok());
        let spaced = format!("{} {}", "x".repeat(20), "y".repeat(20));
        let e = err(&[("API_TOKEN", &spaced)]);
        assert!(e.starts_with("API_TOKEN: "), "{e}");
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn networks_match_by_prefix() {
        let c = parse_cidrs("203.0.113.0/24, 2001:db8::/32 198.51.100.7").unwrap();
        assert!(c[0].contains(ip("203.0.113.200")) && !c[0].contains(ip("203.0.114.1")));
        assert!(c[1].contains(ip("2001:db8:ffff::1")) && !c[1].contains(ip("2001:db9::1")));
        assert!(c[2].contains(ip("198.51.100.7")) && !c[2].contains(ip("198.51.100.8")));
        // an IPv4 peer shown as an IPv6-mapped address still matches
        assert!(c[0].contains(ip("::ffff:203.0.113.5")));
        assert!(!c[0].contains(ip("2001:db8::1")));
        assert!(parse_cidrs("0.0.0.0/0").unwrap()[0].contains(ip("8.8.8.8")));
        for bad in ["nope", "10.0.0.0/33", "10.0.0.0/x", "::/129"] {
            assert!(parse_cidrs(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn new_settings_have_defaults_and_errors_name_them() {
        let none = |_: &str| None;
        let c = Config::from_lookup(&none).ok().unwrap();
        assert_eq!(c.max_bookings_per_hour, 20);
        assert!(c.trusted_proxies.is_empty());
        let m: std::collections::HashMap<&str, &str> = [
            ("MAX_BOOKINGS_PER_HOUR", "0"),
            ("TRUSTED_PROXIES", "10.1.0.0/16"),
        ]
        .into();
        let c = Config::from_lookup(&|k| m.get(k).map(|v| (*v).to_owned()))
            .ok()
            .unwrap();
        assert_eq!((c.max_bookings_per_hour, c.trusted_proxies.len()), (0, 1));
        let m: std::collections::HashMap<&str, &str> = [("TRUSTED_PROXIES", "lan")].into();
        let e = Config::from_lookup(&|k| m.get(k).map(|v| (*v).to_owned()))
            .err()
            .unwrap();
        assert!(e.starts_with("TRUSTED_PROXIES:"), "{e}");
        let m: std::collections::HashMap<&str, &str> = [("MAX_BOOKINGS_PER_HOUR", "-1")].into();
        let e = Config::from_lookup(&|k| m.get(k).map(|v| (*v).to_owned()))
            .err()
            .unwrap();
        assert!(e.starts_with("MAX_BOOKINGS_PER_HOUR:"), "{e}");
    }
}
