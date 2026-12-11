//! The Slack notice: one short message to an incoming webhook when a call is booked or cancelled.
//!
//! It is sent after the visitor has been answered, never holds a booking up, and is tried at most twice.
//! The webhook address is a secret (whoever has it can post to the channel): it is never logged, and a
//! failure is logged with its status only.

use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::booking;
use crate::config::Config;

/// Tries for one message, the first included.
const TRIES: u32 = 2;
/// Wait before the second try.
const PAUSE: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct Slack {
    http: reqwest::Client,
    url: String,
    pause: Duration,
}

/// What a message is about. The visitor's words are escaped when the message is made.
pub struct Notice<'a> {
    pub name: &'a str,
    pub email: &'a str,
    pub start: DateTime<Utc>,
    pub phone_call: bool,
    /// The visitor's video link, if the call has one.
    pub meet: &'a str,
    pub reference: Option<&'a str>,
    /// The name of the host whose link the visitor booked from, when there was one.
    pub host: Option<&'a str>,
}

/// Slack reads `&`, `<` and `>` as markup, so text from a visitor has them written out.
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn message(cfg: &Config, what: &str, n: &Notice) -> String {
    let mut text = format!(
        "{what}: {} with {}\nName: {}\nEmail: {}\nWhen: {}\nCall: {}",
        escape(&cfg.event),
        escape(cfg.host_label()),
        escape(n.name),
        escape(n.email),
        escape(&booking::when_short(n.start, cfg.tz)),
        if n.phone_call {
            "Phone call"
        } else {
            "Video call"
        },
    );
    if let Some(host) = n.host {
        text += &format!("\nHost: {}", escape(host));
    }
    if !n.phone_call && !n.meet.is_empty() {
        text += &format!("\nVideo: {}", escape(n.meet));
    }
    if let Some(r) = n.reference {
        text += &format!("\nRef: {}", escape(r));
    }
    text
}

/// The message for a new booking.
pub fn booked(cfg: &Config, n: &Notice) -> String {
    message(cfg, "New booking", n)
}

/// The message for a cancellation.
pub fn cancelled(cfg: &Config, n: &Notice) -> String {
    message(cfg, "Cancelled", n)
}

/// Why a request failed, in a word that cannot carry the address.
fn class(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else {
        "other"
    }
}

impl Slack {
    pub fn new(url: &str) -> Result<Self, String> {
        Self::with_pause(url, PAUSE)
    }

    pub fn with_pause(url: &str, pause: Duration) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            // the address is a secret that belongs to Slack only: it is not followed anywhere else
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("http client: {}", e.without_url()))?;
        Ok(Self {
            http,
            url: url.to_owned(),
            pause,
        })
    }

    /// Posts `{"text": ...}`, trying at most twice. True once Slack has accepted it.
    pub async fn send(&self, text: &str) -> bool {
        let body = serde_json::json!({ "text": text }).to_string();
        for attempt in 1..=TRIES {
            let sent = self
                .http
                .post(&self.url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone())
                .send()
                .await;
            match sent {
                Ok(res) if res.status().is_success() => return true,
                Ok(res) => tracing::warn!(
                    status = res.status().as_u16(),
                    attempt,
                    outcome = "slack_refused",
                    "slack"
                ),
                Err(e) => tracing::warn!(
                    error = class(&e),
                    attempt,
                    outcome = "slack_failed",
                    "slack"
                ),
            }
            if attempt < TRIES {
                tokio::time::sleep(self.pause).await;
            }
        }
        false
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::testutil::config;

    /// A webhook on this machine. It answers each request with the next status in `statuses` (the last
    /// one for any after that) and keeps what it was sent. Returns its address and the bodies received.
    pub async fn serve(statuses: Vec<u16>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/services/T000/B000/not-a-real-secret",
            listener.local_addr().unwrap()
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                let body = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                        let want = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if rest.len() >= want || n == 0 {
                            break rest.to_owned();
                        }
                    } else if n == 0 {
                        break String::new();
                    }
                };
                let status = {
                    let mut seen = kept.lock().unwrap();
                    seen.push(body);
                    statuses[(seen.len() - 1).min(statuses.len() - 1)]
                };
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (url, seen)
    }

    fn notice<'a>(name: &'a str, reference: Option<&'a str>) -> Notice<'a> {
        Notice {
            name,
            email: "ada@example.com",
            // 2026-11-30 15:00 UTC
            start: DateTime::from_timestamp(1_796_050_800, 0).unwrap(),
            phone_call: false,
            meet: "https://meet.example.com/abc?x=1&y=2",
            reference,
            host: None,
        }
    }

    #[test]
    fn slack_markup_characters_are_written_out() {
        assert_eq!(escape("a & b < c > d"), "a &amp; b &lt; c &gt; d");
        // an existing entity is escaped too, so what Slack shows is exactly what was typed
        assert_eq!(escape("&lt;"), "&amp;lt;");
        assert_eq!(escape("plain"), "plain");
    }

    #[test]
    fn the_message_says_what_happened_who_when_and_how() {
        let cfg = config(&[
            ("EVENT_NAME", "Intro call"),
            ("HOST_NAME", "Sam"),
            ("TIMEZONE", "America/New_York"),
        ]);
        let text = booked(&cfg, &notice("Ada", Some("campaign:42")));
        assert_eq!(
            text,
            "New booking: Intro call with Sam\nName: Ada\nEmail: ada@example.com\n\
             When: Mon Nov 30, 10:00 AM EST\nCall: Video call\n\
             Video: https://meet.example.com/abc?x=1&amp;y=2\nRef: campaign:42"
        );
        let text = cancelled(&cfg, &notice("Ada", None));
        assert!(
            text.starts_with("Cancelled: Intro call with Sam\n"),
            "{text}"
        );
        assert!(!text.contains("Ref:"));
        // a phone call has no video line
        let phone = Notice {
            phone_call: true,
            ..notice("Ada", None)
        };
        let text = booked(&cfg, &phone);
        assert!(
            text.contains("Call: Phone call") && !text.contains("Video:"),
            "{text}"
        );
    }

    #[test]
    fn a_booking_from_a_hosts_link_names_the_host() {
        let cfg = config(&[("EVENT_NAME", "Intro call"), ("HOST_NAME", "Sam")]);
        let named = Notice {
            host: Some("Alex <Example> & Co"),
            ..notice("Ada", Some("campaign:42"))
        };
        let text = booked(&cfg, &named);
        assert!(
            text.contains("\nCall: Video call\nHost: Alex &lt;Example&gt; &amp; Co\nVideo: "),
            "{text}"
        );
        assert!(text.ends_with("Ref: campaign:42"), "{text}");
        assert!(cancelled(&cfg, &named).contains("\nHost: Alex &lt;Example&gt; &amp; Co"));
        // without one the message has no Host line at all
        assert!(!booked(&cfg, &notice("Ada", None)).contains("Host:"));
    }

    #[test]
    fn what_a_visitor_typed_cannot_make_markup() {
        let cfg = config(&[]);
        let sneaky = Notice {
            email: "a@b.co",
            ..notice("<!channel> & <https://evil.example|click>", None)
        };
        let text = booked(&cfg, &sneaky);
        assert!(
            !text.contains("<!channel>") && !text.contains("<https"),
            "{text}"
        );
        assert!(
            text.contains("&lt;!channel&gt; &amp; &lt;https://evil.example|click&gt;"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_refused_message_is_tried_once_more_and_then_given_up() {
        // the first answer is a failure, the second is fine: two requests, delivered
        let (url, seen) = serve(vec![500, 200]).await;
        let slack = Slack::with_pause(&url, Duration::from_millis(1)).unwrap();
        assert!(slack.send("hello & goodbye").await);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            let sent: serde_json::Value = serde_json::from_str(&seen[1]).unwrap();
            assert_eq!(sent, serde_json::json!({"text": "hello & goodbye"}));
        }
        // always failing: exactly two requests, then false
        let (url, seen) = serve(vec![500]).await;
        let slack = Slack::with_pause(&url, Duration::from_millis(1)).unwrap();
        assert!(!slack.send("x").await);
        assert_eq!(seen.lock().unwrap().len(), 2);
        // a redirect is a failure, not followed
        let (url, seen) = serve(vec![302]).await;
        let slack = Slack::with_pause(&url, Duration::from_millis(1)).unwrap();
        assert!(!slack.send("x").await);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_webhook_that_cannot_be_reached_gives_up_quietly() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let slack = Slack::with_pause(
            &format!("http://127.0.0.1:{port}/x"),
            Duration::from_millis(1),
        )
        .unwrap();
        assert!(!slack.send("x").await);
    }
}
