//! Google Calendar, optional.
//!
//! - Each booking becomes an event on the owner's calendar with the visitor as a guest, and a video call
//!   gets its own fresh Google Meet link. Google sends the visitor the invite.
//! - The owner's busy times (`freeBusy.query`) are taken out of the slots on offer.
//!
//! On when `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` and `GOOGLE_REFRESH_TOKEN` are all set (get the
//! refresh token with `openslot google-auth`). Scopes: `calendar.events` and `calendar.freebusy`.
//!
//! A booking never fails because Google did: the caller falls back to the emailed invite, and a busy-time
//! lookup that fails leaves the schedule as it is. Error text here carries Google's status and error code
//! only, never a credential.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::config::GoogleCfg;

pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const API_URL: &str = "https://www.googleapis.com/calendar/v3";
/// Busy times are looked up at most this often.
const BUSY_CACHE: Duration = Duration::from_secs(60);

/// A look for a Meet link that is still being made is cut short: the booking does not wait on it.
const LOOK_PATIENCE: Duration = Duration::from_secs(3);

type BusyCache = tokio::sync::Mutex<Option<(Instant, Vec<(i64, i64)>)>>;

pub struct Google {
    http: reqwest::Client,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    calendar: String,
    token_url: String,
    api_url: String,
    /// The current access token and when it stops being used.
    access: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// How long to wait between looks when Google says the Meet link is still being made.
    poll: Duration,
    busy: BusyCache,
}

pub struct NewEvent<'a> {
    pub start: DateTime<Utc>,
    pub minutes: i64,
    pub attendee: &'a str,
    /// The host's own address, when the booking named one: a second guest, so the call lands on their
    /// calendar too.
    pub host_email: Option<&'a str>,
    pub summary: &'a str,
    pub description: &'a str,
    pub location: &'a str,
    /// The IANA name of the host's zone.
    pub tz: &'a str,
    /// Ask for a Google Meet link.
    pub meet: bool,
    /// Unique per booking; Google uses it to make the Meet link once.
    pub request_id: &'a str,
}

#[derive(Debug)]
pub struct Created {
    pub id: String,
    /// Empty for a phone call, or if Google made the event but no link.
    pub meet: String,
}

/// Percent-encodes one path segment (a calendar id is often an email address).
fn segment(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Google's own error code from a reply body: a short machine word such as `invalid_grant` or
/// `PERMISSION_DENIED`, never the free text (which can quote the guest's address) and never our request.
fn google_error(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let word = match &v["error"] {
        Value::String(code) => code.as_str(),
        Value::Object(o) => o
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| o.get("errors")?.get(0)?.get("reason")?.as_str())
            .unwrap_or_default(),
        _ => "",
    };
    word.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(60)
        .collect()
}

/// The guests of an event: the visitor, and the host when they have an address of their own (and it is
/// not the visitor's).
fn attendees(visitor: &str, host: Option<&str>) -> Value {
    let mut guests = vec![json!({ "email": visitor })];
    if let Some(h) = host.filter(|h| !h.eq_ignore_ascii_case(visitor)) {
        guests.push(json!({ "email": h }));
    }
    Value::Array(guests)
}

fn meet_link(event: &Value) -> String {
    let direct = event["hangoutLink"].as_str();
    let entry = event["conferenceData"]["entryPoints"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["entryPointType"] == "video"))
        .and_then(|e| e["uri"].as_str());
    direct
        .or(entry)
        .filter(|l| l.starts_with("https://meet.google.com/"))
        .unwrap_or_default()
        .to_owned()
}

/// The `(start, end)` Unix seconds of every busy span in a `freeBusy` reply.
fn busy_spans(reply: &Value, calendar: &str) -> Result<Vec<(i64, i64)>, String> {
    let calendars = reply["calendars"]
        .as_object()
        .ok_or("busy: unreadable reply")?;
    // Google answers under the id it was asked about; if it echoes a different spelling, take the only one.
    let entry = calendars
        .get(calendar)
        .or_else(|| {
            if calendars.len() == 1 {
                calendars.values().next()
            } else {
                None
            }
        })
        .ok_or("busy: calendar missing from reply")?;
    if let Some(first) = entry["errors"].as_array().and_then(|e| e.first()) {
        return Err(format!(
            "busy: {}",
            first["reason"].as_str().unwrap_or("error")
        ));
    }
    let at = |v: &Value| {
        v.as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp())
    };
    Ok(entry["busy"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|b| Some((at(&b["start"])?, at(&b["end"])?)))
                .collect()
        })
        .unwrap_or_default())
}

impl Google {
    pub fn from_config(c: &GoogleCfg) -> Result<Self, String> {
        Self::new(
            c.client_id.clone(),
            c.client_secret.clone(),
            c.refresh_token.clone(),
            c.calendar.clone(),
            TOKEN_URL.to_owned(),
            API_URL.to_owned(),
        )
    }

    pub fn new(
        client_id: String,
        client_secret: String,
        refresh_token: String,
        calendar: String,
        token_url: String,
        api_url: String,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("http client: {}", e.without_url()))?;
        Ok(Self {
            http,
            client_id,
            client_secret,
            refresh_token,
            calendar,
            token_url,
            api_url,
            access: tokio::sync::Mutex::new(None),
            poll: Duration::from_millis(700),
            busy: tokio::sync::Mutex::new(None),
        })
    }

    async fn token(&self) -> Result<String, String> {
        let mut access = self.access.lock().await;
        if let Some((token, until)) = access.as_ref()
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        let res = self
            .http
            .post(&self.token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("refresh_token", self.refresh_token.as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("token: {}", e.without_url()))?;
        let status = res.status();
        let body = res
            .bytes()
            .await
            .map_err(|e| format!("token: {}", e.without_url()))?;
        if !status.is_success() {
            return Err(format!(
                "token: http {} {}",
                status.as_u16(),
                google_error(&body)
            ));
        }
        let v: Value =
            serde_json::from_slice(&body).map_err(|_| "token: unreadable reply".to_owned())?;
        let token = v["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or("token: none in reply")?
            .to_owned();
        // Bounded both ways: a huge value from the reply must not overflow the clock arithmetic below.
        let life = v["expires_in"]
            .as_u64()
            .unwrap_or(600)
            .saturating_sub(120)
            .clamp(30, 86_400);
        *access = Some((token.clone(), Instant::now() + Duration::from_secs(life)));
        Ok(token)
    }

    fn events_url(&self) -> String {
        format!(
            "{}/calendars/{}/events",
            self.api_url,
            segment(&self.calendar)
        )
    }

    async fn call(
        &self,
        req: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<(u16, Vec<u8>), String> {
        let res = req
            .bearer_auth(self.token().await?)
            .send()
            .await
            .map_err(|e| format!("{what}: {}", e.without_url()))?;
        let status = res.status().as_u16();
        let body = res
            .bytes()
            .await
            .map_err(|e| format!("{what}: {}", e.without_url()))?;
        Ok((status, body.to_vec()))
    }

    /// Puts the call on the calendar and has Google invite the visitor.
    pub async fn create(&self, ev: &NewEvent<'_>) -> Result<Created, String> {
        let end = ev.start + chrono::Duration::minutes(ev.minutes);
        let stamp = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut body = json!({
            "summary": ev.summary,
            "description": ev.description,
            "start": { "dateTime": stamp(ev.start), "timeZone": ev.tz },
            "end": { "dateTime": stamp(end), "timeZone": ev.tz },
            "attendees": attendees(ev.attendee, ev.host_email),
            "guestsCanInviteOthers": false,
            "guestsCanModify": false,
            "reminders": { "useDefault": true },
        });
        if !ev.location.is_empty() {
            body["location"] = json!(ev.location);
        }
        if ev.meet {
            body["conferenceData"] = json!({
                "createRequest": { "requestId": ev.request_id, "conferenceSolutionKey": { "type": "hangoutsMeet" } }
            });
        }
        let req = self
            .http
            .post(self.events_url())
            .query(&[("sendUpdates", "all"), ("conferenceDataVersion", "1")])
            .header("content-type", "application/json")
            .body(body.to_string());
        let (status, reply) = self.call(req, "create").await?;
        if !(200..300).contains(&status) {
            return Err(format!("create: http {status} {}", google_error(&reply)));
        }
        let event: Value =
            serde_json::from_slice(&reply).map_err(|_| "create: unreadable reply".to_owned())?;
        let id = event["id"]
            .as_str()
            .filter(|i| !i.is_empty())
            .ok_or("create: no event id")?
            .to_owned();
        let mut meet = if ev.meet {
            meet_link(&event)
        } else {
            String::new()
        };
        // Google may answer before the link exists ("pending"); look again a few times.
        for _ in 0..3 {
            if !ev.meet || !meet.is_empty() {
                break;
            }
            tokio::time::sleep(self.poll).await;
            let url = format!("{}/{}", self.events_url(), segment(&id));
            let look = self.http.get(url).timeout(LOOK_PATIENCE);
            if let Ok((200, again)) = self.call(look, "look").await {
                meet = serde_json::from_slice::<Value>(&again)
                    .map(|e| meet_link(&e))
                    .unwrap_or_default();
            }
        }
        Ok(Created { id, meet })
    }

    /// Removes the event; Google tells the visitor. An event that is already gone counts as done.
    pub async fn delete(&self, id: &str) -> Result<(), String> {
        let url = format!("{}/{}", self.events_url(), segment(id));
        let (status, reply) = self
            .call(
                self.http.delete(url).query(&[("sendUpdates", "all")]),
                "delete",
            )
            .await?;
        match status {
            200..=299 | 404 | 410 => Ok(()),
            _ => Err(format!("delete: http {status} {}", google_error(&reply))),
        }
    }

    /// The owner's busy spans between `from` and `to`, asked of Google now.
    pub async fn busy_fresh(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(i64, i64)>, String> {
        let stamp = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let body = json!({ "timeMin": stamp(from), "timeMax": stamp(to), "items": [ { "id": self.calendar } ] });
        let req = self
            .http
            .post(format!("{}/freeBusy", self.api_url))
            .header("content-type", "application/json")
            .body(body.to_string());
        let (status, reply) = self.call(req, "busy").await?;
        if !(200..300).contains(&status) {
            return Err(format!("busy: http {status} {}", google_error(&reply)));
        }
        let v: Value =
            serde_json::from_slice(&reply).map_err(|_| "busy: unreadable reply".to_owned())?;
        busy_spans(&v, &self.calendar)
    }

    /// Busy spans for the slot list, looked up at most once a minute. If Google can't be asked the
    /// answer is "nothing busy" (the schedule is offered unchanged) and the failure is logged once per try.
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
                tracing::error!(error = %e, outcome = "google_busy_failed", "slots");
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
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::routing::{delete, post};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A Google on this machine. Other tests use it too, to see what an event was made with.
    #[derive(Default)]
    pub struct Fake {
        tokens: AtomicUsize,
        looks: AtomicUsize,
        deleted: AtomicUsize,
        busy_calls: AtomicUsize,
        /// Refuse the refresh token.
        revoked: bool,
        /// Give a token that claims to last longer than the clock can count.
        endless: bool,
        /// Answer the insert without a link, and give it on the second look.
        slow_link: bool,
        /// Answer freeBusy with an error.
        busy_fails: bool,
        /// Each event made (its address and body) and each busy-time question, as text.
        pub seen: std::sync::Mutex<Vec<String>>,
    }

    pub async fn serve(fake: Arc<Fake>) -> Google {
        let app = Router::new()
            .route(
                "/token",
                post(|State(f): State<Arc<Fake>>, body: Bytes| async move {
                    f.tokens.fetch_add(1, Ordering::SeqCst);
                    let body = String::from_utf8_lossy(&body).into_owned();
                    assert!(body.contains("grant_type=refresh_token") && body.contains("refresh_token=s3cret-refresh"));
                    if f.revoked {
                        (StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#)
                    } else if f.endless {
                        (StatusCode::OK, r#"{"access_token":"at1","expires_in":18446744073709551615}"#)
                    } else {
                        (StatusCode::OK, r#"{"access_token":"at1","expires_in":3600}"#)
                    }
                }),
            )
            .route(
                "/calendars/{cal}/events",
                post(|State(f): State<Arc<Fake>>, uri: Uri, headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(headers["authorization"], "Bearer at1");
                    f.seen.lock().unwrap().push(format!("{} {}", uri, String::from_utf8_lossy(&body)));
                    if f.slow_link {
                        r#"{"id":"ev1","conferenceData":{"createRequest":{"status":{"statusCode":"pending"}}}}"#
                    } else {
                        r#"{"id":"ev1","hangoutLink":"https://meet.google.com/abc-defg-hij"}"#
                    }
                }),
            )
            .route(
                "/calendars/{cal}/events/{id}",
                delete(|State(f): State<Arc<Fake>>, uri: Uri| async move {
                    assert!(uri.query().unwrap_or_default().contains("sendUpdates=all"));
                    f.deleted.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                })
                .get(|State(f): State<Arc<Fake>>| async move {
                    if f.looks.fetch_add(1, Ordering::SeqCst) == 0 {
                        r#"{"id":"ev1"}"#
                    } else {
                        r#"{"id":"ev1","conferenceData":{"entryPoints":[{"entryPointType":"video","uri":"https://meet.google.com/xyz-abcd-efg"}]}}"#
                    }
                }),
            )
            .route(
                "/freeBusy",
                post(|State(f): State<Arc<Fake>>, headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(headers["authorization"], "Bearer at1");
                    f.busy_calls.fetch_add(1, Ordering::SeqCst);
                    f.seen.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
                    if f.busy_fails {
                        (StatusCode::FORBIDDEN, r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Cannot invite guest@example.org"}}"#)
                    } else {
                        (
                            StatusCode::OK,
                            r#"{"calendars":{"me@example.com":{"busy":[{"start":"2026-11-30T15:00:00Z","end":"2026-11-30T16:00:00Z"},{"start":"bad","end":"2026-11-30T16:00:00Z"}]}}}"#,
                        )
                    }
                }),
            )
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut g = Google::new(
            "cid".into(),
            "s3cret-client".into(),
            "s3cret-refresh".into(),
            "me@example.com".into(),
            format!("{base}/token"),
            base,
        )
        .unwrap();
        g.poll = Duration::from_millis(5);
        g
    }

    fn event(meet: bool) -> NewEvent<'static> {
        NewEvent {
            start: DateTime::parse_from_rfc3339("2026-11-30T15:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            minutes: 30,
            attendee: "ada@example.com",
            host_email: None,
            summary: "30-minute call with Sam",
            description: "fixed text",
            location: if meet { "" } else { "Phone call" },
            tz: "Europe/London",
            meet,
            request_id: "req-1",
        }
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[tokio::test]
    async fn video_call_gets_a_link_and_the_token_is_reused() {
        let fake = Arc::new(Fake::default());
        let g = serve(fake.clone()).await;
        let made = g.create(&event(true)).await.unwrap();
        assert_eq!(
            (made.id.as_str(), made.meet.as_str()),
            ("ev1", "https://meet.google.com/abc-defg-hij")
        );
        g.delete("ev1").await.unwrap();
        assert_eq!(fake.tokens.load(Ordering::SeqCst), 1);
        assert_eq!(fake.deleted.load(Ordering::SeqCst), 1);
        let seen = fake.seen.lock().unwrap();
        // the calendar id is escaped, Google is asked to invite the guest and to make a Meet link
        assert!(seen[0].starts_with("/calendars/me%40example.com/events?"));
        assert!(seen[0].contains("sendUpdates=all") && seen[0].contains("conferenceDataVersion=1"));
        assert!(
            seen[0].contains(r#""email":"ada@example.com""#)
                && seen[0].contains(r#""type":"hangoutsMeet""#)
        );
        assert!(
            seen[0].contains(r#""dateTime":"2026-11-30T15:30:00Z""#)
                && seen[0].contains(r#""requestId":"req-1""#)
        );
        // the host's zone, not a fixed one
        assert!(seen[0].contains(r#""timeZone":"Europe/London""#));
    }

    #[test]
    fn the_host_is_a_second_guest_unless_it_is_the_visitor() {
        assert_eq!(
            attendees("ada@example.com", None),
            json!([{"email": "ada@example.com"}])
        );
        assert_eq!(
            attendees("ada@example.com", Some("alex@example.com")),
            json!([{"email": "ada@example.com"}, {"email": "alex@example.com"}])
        );
        // the same inbox twice would be two invitations to one person
        assert_eq!(
            attendees("ada@example.com", Some("ADA@example.com")),
            json!([{"email": "ada@example.com"}])
        );
    }

    #[tokio::test]
    async fn a_host_with_an_address_is_invited_to_the_event_too() {
        let fake = Arc::new(Fake::default());
        let g = serve(fake.clone()).await;
        let ev = NewEvent {
            host_email: Some("alex@example.com"),
            summary: "30-minute call with Alex Example",
            ..event(true)
        };
        g.create(&ev).await.unwrap();
        let seen = fake.seen.lock().unwrap();
        let sent: Value = serde_json::from_str(seen[0].split_once(' ').unwrap().1).unwrap();
        assert_eq!(
            sent["attendees"],
            json!([{"email": "ada@example.com"}, {"email": "alex@example.com"}])
        );
        assert_eq!(sent["summary"], "30-minute call with Alex Example");
        assert!(
            seen[0].contains("sendUpdates=all"),
            "Google sends both invites"
        );
    }

    #[tokio::test]
    async fn phone_call_asks_for_no_link() {
        let fake = Arc::new(Fake::default());
        let g = serve(fake.clone()).await;
        let made = g.create(&event(false)).await.unwrap();
        assert!(made.meet.is_empty());
        let seen = fake.seen.lock().unwrap();
        assert!(
            !seen[0].contains("conferenceData\"") && seen[0].contains(r#""location":"Phone call""#)
        );
    }

    #[tokio::test]
    async fn a_link_that_is_still_being_made_is_waited_for() {
        let fake = Arc::new(Fake {
            slow_link: true,
            ..Default::default()
        });
        let g = serve(fake.clone()).await;
        let made = g.create(&event(true)).await.unwrap();
        assert_eq!(made.meet, "https://meet.google.com/xyz-abcd-efg");
        assert_eq!(fake.looks.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refused_token_is_an_error_without_secrets() {
        let fake = Arc::new(Fake {
            revoked: true,
            ..Default::default()
        });
        let g = serve(fake).await;
        let err = g.create(&event(true)).await.unwrap_err();
        assert!(
            err.contains("http 400") && err.contains("invalid_grant"),
            "{err}"
        );
        assert!(!err.contains("s3cret"));
    }

    #[tokio::test]
    async fn an_absurd_token_lifetime_is_cut_down_not_added_to_the_clock() {
        let fake = Arc::new(Fake {
            endless: true,
            ..Default::default()
        });
        let g = serve(fake.clone()).await;
        g.create(&event(false)).await.unwrap();
        g.delete("ev1").await.unwrap();
        assert_eq!(fake.tokens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn only_real_meet_links_are_passed_on() {
        assert_eq!(
            meet_link(&json!({"hangoutLink": "https://evil.example/x"})),
            ""
        );
        assert_eq!(
            meet_link(&json!({"hangoutLink": "https://meet.google.com/a"})),
            "https://meet.google.com/a"
        );
        assert_eq!(meet_link(&json!({})), "");
    }

    #[tokio::test]
    async fn busy_times_come_back_as_spans_and_are_cached_for_a_minute() {
        let fake = Arc::new(Fake::default());
        let g = serve(fake.clone()).await;
        let (from, to) = (utc("2026-11-27T00:00:00Z"), utc("2026-12-20T00:00:00Z"));
        let spans = g.busy_cached(from, to).await;
        // the unreadable span is skipped, the good one is kept
        assert_eq!(
            spans,
            vec![(
                utc("2026-11-30T15:00:00Z").timestamp(),
                utc("2026-11-30T16:00:00Z").timestamp()
            )]
        );
        assert_eq!(g.busy_cached(from, to).await, spans);
        assert_eq!(
            fake.busy_calls.load(Ordering::SeqCst),
            1,
            "second look is served from the cache"
        );
        {
            let seen = fake.seen.lock().unwrap();
            assert!(
                seen[0].contains(r#""timeMin":"2026-11-27T00:00:00Z""#)
                    && seen[0].contains(r#""id":"me@example.com""#)
            );
        }
        // a fresh look bypasses the cache
        g.busy_fresh(from, to).await.unwrap();
        assert_eq!(fake.busy_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn if_google_cannot_be_asked_nothing_is_busy() {
        let fake = Arc::new(Fake {
            busy_fails: true,
            ..Default::default()
        });
        let g = serve(fake.clone()).await;
        let (from, to) = (utc("2026-11-27T00:00:00Z"), utc("2026-12-20T00:00:00Z"));
        let err = g.busy_fresh(from, to).await.unwrap_err();
        assert!(
            err.contains("http 403")
                && err.contains("PERMISSION_DENIED")
                && !err.contains("example.org")
                && !err.contains("s3cret"),
            "{err}"
        );
        assert!(g.busy_cached(from, to).await.is_empty());
        // the failure is remembered for the cache period, so the server is not hammered
        assert!(g.busy_cached(from, to).await.is_empty());
        assert_eq!(fake.busy_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn busy_reply_parsing() {
        let v = json!({"calendars": {"primary": {"busy": [{"start": "2026-11-30T15:00:00Z", "end": "2026-11-30T15:30:00Z"}]}}});
        assert_eq!(busy_spans(&v, "primary").unwrap().len(), 1);
        // another spelling of the id is accepted when it is the only calendar
        assert_eq!(busy_spans(&v, "me@example.com").unwrap().len(), 1);
        let err =
            json!({"calendars": {"primary": {"errors": [{"reason": "notFound"}], "busy": []}}});
        assert!(
            busy_spans(&err, "primary")
                .unwrap_err()
                .contains("notFound")
        );
        assert!(busy_spans(&json!({}), "primary").is_err());
    }
}
