//! A CalDAV calendar, optional: any server that speaks RFC 4791 (your own mail suite, Nextcloud,
//! Radicale, Baikal and others).
//!
//! - Each booking is put on the owner's calendar as one event. The visitor still gets the emailed
//!   invite from this server: nothing about them is handed to the calendar except what the owner's
//!   own copy of the invite already says.
//! - The owner's busy times (a `free-busy-query` report) are taken out of the slots on offer.
//!
//! On when `CALDAV_URL`, `CALDAV_USER` and `CALDAV_PASSWORD` are all set. `CALDAV_URL` is the address
//! of one calendar, not of the server.
//!
//! A booking never fails because the calendar did: the owner then gets the emailed invite instead, and
//! a busy-time lookup that fails leaves the schedule as it is. Error text here carries the HTTP status
//! only, never a credential and never the server's own words.

use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDateTime, Utc};

use crate::config::CalDavCfg;

/// Busy times are looked up at most this often.
const BUSY_CACHE: Duration = Duration::from_secs(60);
/// A free/busy answer larger than this is not read: a calendar's busy list is a few kilobytes.
const MAX_REPLY: usize = 1 << 20;

type BusyCache = tokio::sync::Mutex<Option<(Instant, Vec<(i64, i64)>)>>;

pub struct CalDav {
    http: reqwest::Client,
    /// The calendar collection, ending in `/`.
    url: String,
    user: String,
    password: String,
    busy: BusyCache,
}

/// The file name of one event inside the calendar: the invite's UID with anything but letters, digits,
/// `-`, `.` and `_` turned into `-`, plus `.ics`.
pub fn resource_name(uid: &str) -> String {
    let safe: String = uid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(120)
        .collect();
    format!("{}.ics", safe.trim_matches('.'))
}

/// `20261130T150000Z` as Unix seconds. Free/busy times are always in UTC (RFC 5545 section 3.8.2.6).
fn utc_stamp(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%S")
        .ok()
        .map(|t| t.and_utc().timestamp())
}

/// The seconds in an RFC 5545 duration such as `PT30M`, `P1D` or `P1DT2H`. Negative ones are refused.
fn duration_secs(s: &str) -> Option<i64> {
    let s = s.strip_prefix('+').unwrap_or(s);
    let mut rest = s.strip_prefix('P')?;
    let (mut total, mut in_time, mut any) = (0i64, false, false);
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('T') {
            in_time = true;
            rest = r;
            continue;
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits > 9 {
            return None;
        }
        let n: i64 = rest[..digits].parse().ok()?;
        let unit = rest[digits..].chars().next()?;
        let secs = match (unit, in_time) {
            ('W', false) => 7 * 86_400,
            ('D', false) => 86_400,
            ('H', true) => 3600,
            ('M', true) => 60,
            ('S', true) => 1,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(secs)?)?;
        any = true;
        rest = &rest[digits + 1..];
    }
    any.then_some(total)
}

/// The `(start, end)` Unix seconds of every busy period in a `VFREEBUSY` answer. Periods marked `FREE`
/// are left out; tentative and "unavailable" ones count as busy. A period that cannot be read is skipped.
fn busy_spans(calendar: &str) -> Result<Vec<(i64, i64)>, String> {
    // unfold: a line break followed by a space or tab continues the line before it
    let text = calendar
        .replace("\r\n", "\n")
        .replace("\n ", "")
        .replace("\n\t", "");
    if !text
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("BEGIN:VFREEBUSY"))
    {
        return Err("busy: unreadable reply".to_owned());
    }
    let mut spans = Vec::new();
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let mut params = name.split(';');
        if !params
            .next()
            .is_some_and(|n| n.trim().eq_ignore_ascii_case("FREEBUSY"))
        {
            continue;
        }
        let free = params.any(|p| {
            p.split_once('=').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("FBTYPE")
                    && v.trim().trim_matches('"').eq_ignore_ascii_case("FREE")
            })
        });
        if free {
            continue;
        }
        for period in value.split(',') {
            let Some((from, to)) = period.trim().split_once('/') else {
                continue;
            };
            let Some(start) = utc_stamp(from) else {
                continue;
            };
            let end = match utc_stamp(to) {
                Some(end) => Some(end),
                None => duration_secs(to).and_then(|d| start.checked_add(d)),
            };
            if let Some(end) = end.filter(|e| *e > start) {
                spans.push((start, end));
            }
        }
    }
    Ok(spans)
}

impl CalDav {
    pub fn from_config(c: &CalDavCfg) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            // the password goes only to the address that was configured, never to where it points
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("http client: {}", e.without_url()))?;
        Ok(Self {
            http,
            url: c.url.clone(),
            user: c.user.clone(),
            password: c.password.clone(),
            busy: tokio::sync::Mutex::new(None),
        })
    }

    async fn call(
        &self,
        req: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<(u16, Vec<u8>), String> {
        let mut res = req
            .basic_auth(&self.user, Some(&self.password))
            .send()
            .await
            .map_err(|e| format!("{what}: {}", e.without_url()))?;
        let status = res.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|e| format!("{what}: {}", e.without_url()))?
        {
            if body.len() + chunk.len() > MAX_REPLY {
                return Err(format!("{what}: reply too large"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    }

    /// Puts one event on the calendar under `name` (see `resource_name`). It never replaces an event
    /// that is already there.
    pub async fn put(&self, name: &str, ics: String) -> Result<(), String> {
        let req = self
            .http
            .put(format!("{}{name}", self.url))
            .header("content-type", "text/calendar; charset=utf-8")
            .header("if-none-match", "*")
            .body(ics);
        match self.call(req, "put").await?.0 {
            200..=299 => Ok(()),
            status => Err(format!("put: http {status}")),
        }
    }

    /// Removes the event. One that is already gone counts as done.
    pub async fn delete(&self, name: &str) -> Result<(), String> {
        // only names this program made: a stored value from another calendar setup is not sent anywhere
        if name != resource_name(name.strip_suffix(".ics").unwrap_or(name)) {
            return Ok(());
        }
        let req = self.http.delete(format!("{}{name}", self.url));
        match self.call(req, "delete").await?.0 {
            200..=299 | 404 | 410 => Ok(()),
            status => Err(format!("delete: http {status}")),
        }
    }

    /// The owner's busy spans between `from` and `to`, asked of the calendar now.
    pub async fn busy_fresh(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(i64, i64)>, String> {
        let stamp = |t: DateTime<Utc>| t.format("%Y%m%dT%H%M%SZ").to_string();
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <C:free-busy-query xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <C:time-range start=\"{}\" end=\"{}\"/></C:free-busy-query>",
            stamp(from),
            stamp(to)
        );
        let method = reqwest::Method::from_bytes(b"REPORT").map_err(|_| "busy: bad method")?;
        let req = self
            .http
            .request(method, &self.url)
            .header("content-type", "application/xml; charset=utf-8")
            .header("depth", "1")
            .body(body);
        let (status, reply) = self.call(req, "busy").await?;
        if !(200..300).contains(&status) {
            return Err(format!("busy: http {status}"));
        }
        busy_spans(&String::from_utf8_lossy(&reply))
    }

    /// Busy spans for the slot list, looked up at most once a minute. If the calendar can't be asked
    /// the answer is "nothing busy" (the schedule is offered unchanged) and the failure is logged once
    /// per try.
    pub async fn busy_cached(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<(i64, i64)> {
        let mut cache = self.busy.lock().await;
        if let Some((at, spans)) = cache.as_ref()
            && at.elapsed() < BUSY_CACHE
        {
            return spans.clone();
        }
        let spans = match self.busy_fresh(from, to).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, outcome = "caldav_busy_failed", "slots");
                Vec::new()
            }
        };
        *cache = Some((Instant::now(), spans.clone()));
        spans
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A calendar server for tests. It keeps what it was sent and answers free/busy with one busy hour.
    #[derive(Default)]
    pub struct Fake {
        pub busy_calls: AtomicUsize,
        /// Refuse everything, as a server does when the password is wrong.
        pub locked: bool,
        /// The answer to a free/busy question, if not the usual one.
        pub busy_reply: Option<String>,
        /// `METHOD path` and the body of each request, in order.
        pub seen: std::sync::Mutex<Vec<(String, String)>>,
    }

    pub const BUSY_REPLY: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VFREEBUSY\r\n\
        DTSTART:20261127T000000Z\r\nDTEND:20261220T000000Z\r\n\
        FREEBUSY;FBTYPE=BUSY:20261130T150000Z/20261130T160000Z\r\n\
        END:VFREEBUSY\r\nEND:VCALENDAR\r\n";

    impl Fake {
        /// The requests whose first word is `method`.
        pub fn sent(&self, method: &str) -> Vec<(String, String)> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(what, _)| what.starts_with(method))
                .cloned()
                .collect()
        }
    }

    /// The login in a Basic `Authorization` header, as `user:password`; empty if there is none.
    fn basic_login(headers: &HeaderMap) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let value = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Basic "))
            .unwrap_or_default();
        let (mut acc, mut bits, mut out) = (0u32, 0, Vec::new());
        for c in value.bytes().filter(|c| *c != b'=') {
            let Some(v) = T.iter().position(|t| *t == c) else {
                return String::new();
            };
            acc = (acc << 6) | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Starts the fake and returns the address of its calendar.
    pub async fn serve(fake: Arc<Fake>) -> String {
        let handler = |State(f): State<Arc<Fake>>,
                       method: Method,
                       uri: Uri,
                       headers: HeaderMap,
                       body: Bytes| async move {
            if basic_login(&headers) != "sam:example-only" || f.locked {
                return (
                    StatusCode::UNAUTHORIZED,
                    "wrong password for sam".to_owned(),
                );
            }
            let body = String::from_utf8_lossy(&body).into_owned();
            f.seen
                .lock()
                .unwrap()
                .push((format!("{method} {}", uri.path()), body));
            match method.as_str() {
                "PUT" => {
                    assert_eq!(headers["if-none-match"], "*");
                    assert!(
                        headers["content-type"]
                            .to_str()
                            .unwrap()
                            .starts_with("text/calendar")
                    );
                    (StatusCode::CREATED, String::new())
                }
                "DELETE" => (StatusCode::NO_CONTENT, String::new()),
                "REPORT" => {
                    f.busy_calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(headers["depth"], "1");
                    let reply = f
                        .busy_reply
                        .clone()
                        .unwrap_or_else(|| BUSY_REPLY.to_owned());
                    (StatusCode::OK, reply)
                }
                _ => (StatusCode::METHOD_NOT_ALLOWED, String::new()),
            }
        };
        let app = Router::new().fallback(handler).with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/dav/cal/sam/default/",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    async fn client(fake: Arc<Fake>) -> CalDav {
        let url = serve(fake).await;
        CalDav::from_config(&CalDavCfg {
            url,
            user: "sam".into(),
            password: "example-only".into(),
        })
        .unwrap()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[tokio::test]
    async fn an_event_is_put_once_and_removed() {
        let fake = Arc::new(Fake::default());
        let c = client(fake.clone()).await;
        let name = resource_name("1796050800-42@book.example.com");
        assert_eq!(name, "1796050800-42-book.example.com.ics");
        c.put(&name, "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n".into())
            .await
            .unwrap();
        c.delete(&name).await.unwrap();
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen[0].0, format!("PUT /dav/cal/sam/default/{name}"));
        assert!(seen[0].1.starts_with("BEGIN:VCALENDAR"));
        assert_eq!(seen[1].0, format!("DELETE /dav/cal/sam/default/{name}"));
    }

    #[tokio::test]
    async fn a_name_this_program_did_not_make_is_never_sent() {
        let fake = Arc::new(Fake::default());
        let c = client(fake.clone()).await;
        // a Google event id left from another setup, or something with a path in it
        for name in ["abc123googleid", "../other/x.ics", "a/b.ics", ""] {
            c.delete(name).await.unwrap();
        }
        assert!(fake.seen.lock().unwrap().is_empty());
        // a name can never hold a path separator
        assert_eq!(resource_name("../a/b@c"), "-a-b-c.ics");
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_without_the_password_or_the_servers_words() {
        let fake = Arc::new(Fake {
            locked: true,
            ..Default::default()
        });
        let c = client(fake).await;
        let (from, to) = (utc("2026-11-27T00:00:00Z"), utc("2026-12-20T00:00:00Z"));
        for err in [
            c.put("a.ics", String::new()).await.unwrap_err(),
            c.delete("a.ics").await.unwrap_err(),
            c.busy_fresh(from, to).await.unwrap_err(),
        ] {
            assert!(err.ends_with("http 401"), "{err}");
            assert!(
                !err.contains("example-only") && !err.contains("sam"),
                "{err}"
            );
        }
        // and the slot list carries on with nothing busy
        assert!(c.busy_cached(from, to).await.is_empty());
    }

    #[tokio::test]
    async fn busy_times_come_back_as_spans_and_are_cached_for_a_minute() {
        let fake = Arc::new(Fake::default());
        let c = client(fake.clone()).await;
        let (from, to) = (utc("2026-11-27T00:00:00Z"), utc("2026-12-20T00:00:00Z"));
        let spans = c.busy_cached(from, to).await;
        assert_eq!(
            spans,
            vec![(
                utc("2026-11-30T15:00:00Z").timestamp(),
                utc("2026-11-30T16:00:00Z").timestamp()
            )]
        );
        assert_eq!(c.busy_cached(from, to).await, spans);
        assert_eq!(fake.busy_calls.load(Ordering::SeqCst), 1);
        c.busy_fresh(from, to).await.unwrap();
        assert_eq!(fake.busy_calls.load(Ordering::SeqCst), 2);
        let seen = fake.sent("REPORT");
        assert_eq!(seen[0].0, "REPORT /dav/cal/sam/default/");
        assert!(
            seen[0].1.contains("free-busy-query")
                && seen[0]
                    .1
                    .contains(r#"start="20261127T000000Z" end="20261220T000000Z""#)
        );
    }

    #[test]
    fn free_busy_answers_are_read() {
        let reply = "BEGIN:VCALENDAR\nBEGIN:VFREEBUSY\n\
            FREEBUSY:20261130T150000Z/20261130T160000Z,20261201T090000Z/PT30M\n\
            FREEBUSY;FBTYPE=FREE:20261202T090000Z/20261202T100000Z\n\
            FREEBUSY;FBTYPE=BUSY-TENTATIVE:20261203T090000Z/2026120\n 3T100000Z\n\
            freebusy;fbtype=busy-unavailable:20261204T090000Z/P1DT1H\n\
            FREEBUSY:nonsense/20261204T090000Z,20261205T100000Z/20261205T090000Z\n\
            FREEBUSY:20261206T090000/20261206T100000\n\
            END:VFREEBUSY\nEND:VCALENDAR\n";
        let at = |s: &str| utc(s).timestamp();
        assert_eq!(
            busy_spans(reply).unwrap(),
            vec![
                (at("2026-11-30T15:00:00Z"), at("2026-11-30T16:00:00Z")),
                (at("2026-12-01T09:00:00Z"), at("2026-12-01T09:30:00Z")),
                // a folded line, and a tentative hold counts as busy
                (at("2026-12-03T09:00:00Z"), at("2026-12-03T10:00:00Z")),
                (at("2026-12-04T09:00:00Z"), at("2026-12-05T10:00:00Z")),
            ]
        );
        // an empty calendar is an answer; a web page or an error document is not
        assert!(
            busy_spans("BEGIN:VCALENDAR\r\nBEGIN:VFREEBUSY\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n")
                .unwrap()
                .is_empty()
        );
        assert!(busy_spans("<html>Sign in</html>").is_err());
        assert!(busy_spans("").is_err());
    }

    #[test]
    fn durations_are_read_strictly() {
        assert_eq!(duration_secs("PT30M"), Some(1800));
        assert_eq!(duration_secs("P1D"), Some(86_400));
        assert_eq!(duration_secs("P1DT2H3M4S"), Some(86_400 + 7384));
        assert_eq!(duration_secs("P2W"), Some(14 * 86_400));
        assert_eq!(duration_secs("+PT1H"), Some(3600));
        for bad in [
            "",
            "P",
            "PT",
            "-PT1H",
            "PT1D",
            "P1H",
            "PTM",
            "PT99999999999H",
            "1H",
        ] {
            assert_eq!(duration_secs(bad), None, "{bad}");
        }
    }
}
