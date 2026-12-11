//! What a visitor sends, how it is checked, and the fixed words of every email and invite.
//!
//! Rule: nothing the visitor typed (name, phone, note) is echoed into anything sent to the address they
//! gave. Their copy carries fixed text, the time, and links the server made.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::Deserialize;

use crate::config::Config;
use crate::ics::{self, Sender};
use crate::store::Booked;

/// What the booking page posts.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Request {
    pub start: String,
    pub name: String,
    pub email: String,
    /// `video` or `phone`.
    pub mode: String,
    pub phone: String,
    pub note: String,
    /// The visitor's IANA time zone, from their browser.
    pub zone: String,
    /// Honeypot.
    pub website: String,
    /// The reference the page address carried (`?ref=`), if it had a plausible one. Any JSON is read,
    /// so a wrong kind of value is left out instead of refusing the booking.
    #[serde(rename = "ref")]
    pub reference: serde_json::Value,
    /// The key of the host the page was opened for (`?host=`). Read like `ref`: a wrong kind of value, or
    /// a key the hosts file does not have, is left out and the booking goes ahead without a host.
    pub host: serde_json::Value,
}

/// A reference as the page may pass it on: 1 to 200 of letters, digits and `. _ : ~ -`.
pub fn valid_reference(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'~' | b'-'))
}

#[derive(Debug)]
pub struct Booking {
    pub start: DateTime<Utc>,
    pub name: String,
    pub email: String,
    pub phone: String,
    pub phone_call: bool,
    pub note: String,
    /// The visitor's zone, or the host's if theirs was missing or not a real zone.
    pub zone: Tz,
    /// The visitor's video link for a video call: a fresh one from Google Calendar, else from `MEET_URL`;
    /// empty for a phone call or when there is none.
    pub meet: String,
    /// The host's own link to the same room, when it differs from the visitor's (signed passes); else
    /// empty. It goes only to the owner: their email and their calendar entry.
    pub host_meet: String,
    /// Google Calendar holds the event and has sent the visitor its own invite.
    pub invited: bool,
    /// The call is on the owner's own (CalDAV) calendar, so their email needs no invite attached.
    pub on_calendar: bool,
    /// The visitor's `?ref=`, when it was valid. Never shown to the visitor or put in anything sent to them.
    pub reference: Option<String>,
    /// The key of a host in the hosts file, when the visitor booked from that host's link.
    pub host: Option<String>,
}

/// Plausible, not RFC-complete: one `@`, a non-empty local part, a dotted domain, no spaces.
/// lettre's address parser has the final word when the message is built.
pub fn plausible_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        // quoted local parts are legal but let one person write the same inbox many ways: refused
        && !local.contains('"')
        && !domain.contains('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
        && domain.split('.').all(|label| !label.is_empty())
}

/// One line: trimmed, control characters (including CR and LF) become spaces. `None` if too long.
fn one_line(raw: &str, max: usize) -> Option<String> {
    let v: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    (v.chars().count() <= max).then_some(v)
}

/// "Monday, November 30 at 10:00 AM EST"
pub fn when(start: DateTime<Utc>, zone: Tz) -> String {
    start
        .with_timezone(&zone)
        .format("%A, %B %-d at %-I:%M %p %Z")
        .to_string()
}

/// "Mon Nov 30, 10:00 AM EST"
pub fn when_short(start: DateTime<Utc>, zone: Tz) -> String {
    start
        .with_timezone(&zone)
        .format("%a %b %-d, %-I:%M %p %Z")
        .to_string()
}

impl Request {
    pub fn is_bot(&self) -> bool {
        !self.website.trim().is_empty()
    }

    /// Err names the field to fix.
    pub fn validate(self, cfg: &Config) -> Result<Booking, &'static str> {
        let start = DateTime::parse_from_rfc3339(self.start.trim())
            .map_err(|_| "time")?
            .with_timezone(&Utc);
        let name = one_line(&self.name, 120)
            .filter(|v| !v.is_empty())
            .ok_or("name")?;
        let email = one_line(&self.email, 200)
            .filter(|v| plausible_email(v))
            .ok_or("email")?;
        let mode = self.mode.trim().to_ascii_lowercase();
        let phone_call = match (mode.as_str(), cfg.modes.video, cfg.modes.phone) {
            ("video", true, _) => false,
            ("phone", _, true) => true,
            ("", true, false) => false,
            ("", false, true) => true,
            _ => return Err("how you would like to meet"),
        };
        let phone = one_line(&self.phone, 40).ok_or("phone")?;
        if phone_call && phone.chars().filter(char::is_ascii_digit).count() < 7 {
            return Err("phone");
        }
        let note: String = self
            .note
            .trim()
            .replace("\r\n", "\n")
            .chars()
            .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
            .collect();
        if note.chars().count() > 1000 {
            return Err("note");
        }
        let zone = self.zone.trim().parse().unwrap_or(cfg.tz);
        Ok(Booking {
            start,
            name,
            email,
            phone: if phone_call { phone } else { String::new() },
            phone_call,
            note,
            zone,
            meet: String::new(),
            host_meet: String::new(),
            invited: false,
            on_calendar: false,
            // a reference that does not fit is left out, not an error: the booking goes ahead without it
            reference: self
                .reference
                .as_str()
                .filter(|r| valid_reference(r))
                .map(str::to_owned),
            // only a host the hosts file really has: a key made up by the visitor means nothing
            host: self
                .host
                .as_str()
                .and_then(|k| cfg.hosts.get(k))
                .map(|h| h.key.clone()),
        })
    }
}

/// The fixed title used on invites and on the Google Calendar event: "30-minute call with Alex Example"
/// when the booking came from that host's link, else with the host named in the settings.
pub fn summary(cfg: &Config, host: Option<&str>) -> String {
    format!("{} with {}", cfg.event, cfg.speaker(host))
}

fn prodid(cfg: &Config) -> String {
    format!("-//openslot//{}//EN", cfg.domain)
}

/// Where the visitor reads how the call will happen. The words differ a little by place; they are all
/// here so they cannot drift apart.
#[derive(Clone, Copy)]
pub enum Told {
    /// The confirmation email and the emailed invite.
    Email,
    /// The Google Calendar event, which carries its own Meet link.
    GoogleEvent,
    /// The reminder email.
    Reminder,
    /// The page, right after booking. It never shows the link itself: that goes only to the address
    /// they gave. `invited`: Google is sending the invite. `email`: this server sends email.
    Page { invited: bool, email: bool },
}

/// One or two lines of fixed text: how the call will happen.
pub fn how_line(
    cfg: &Config,
    host: Option<&str>,
    phone_call: bool,
    meet: &str,
    told: Told,
) -> String {
    let host = cfg.speaker(host);
    if phone_call {
        return format!("{host} will call you at the number you gave.");
    }
    match told {
        Told::GoogleEvent => "Join with the Google Meet link on this invite.".to_owned(),
        Told::Page { invited: true, .. } => {
            "Google Calendar is sending you an invite with your video link.".to_owned()
        }
        Told::Page { email: true, .. } if !meet.is_empty() => {
            "Your invite has the video link.".to_owned()
        }
        Told::Page { email: true, .. } => {
            format!("{host} will email you the video link before the call.")
        }
        Told::Page { .. } => format!("{host} will send you a video link before the call."),
        Told::Reminder if meet.is_empty() => "Use the video link in your invite.".to_owned(),
        Told::Email if meet.is_empty() => {
            format!("{host} will email you a video link before the call.")
        }
        Told::Email | Told::Reminder => format!("Join by video at the time of the call:\n{meet}"),
    }
}

impl Booking {
    pub fn how(&self) -> &'static str {
        if self.phone_call {
            "Phone call"
        } else {
            "Video call"
        }
    }

    fn how_line(&self, cfg: &Config, told: Told) -> String {
        how_line(cfg, self.host.as_deref(), self.phone_call, &self.meet, told)
    }

    /// What the page says right after booking. `email`: this server sends email.
    pub fn page_line(&self, cfg: &Config, email: bool) -> String {
        let invited = self.invited;
        self.how_line(cfg, Told::Page { invited, email })
    }

    /// What the Google Calendar event says. Fixed text only: Google mails it to the address given.
    pub fn event_description(&self, cfg: &Config, cancel: &str) -> String {
        format!(
            "Your {} with {}.\n{}\n\nNeed to cancel or pick a different time? Use this link:\n{cancel}",
            cfg.event,
            cfg.speaker(self.host.as_deref()),
            self.how_line(cfg, Told::GoogleEvent)
        )
    }

    /// The link the owner joins with: their own when there is one, else the same as the visitor's.
    fn owner_meet(&self) -> &str {
        if self.host_meet.is_empty() {
            &self.meet
        } else {
            &self.host_meet
        }
    }

    /// Where the call happens, as written on this side's copy of the invite.
    fn location(&self, for_owner: bool) -> String {
        let meet = if for_owner {
            self.owner_meet()
        } else {
            &self.meet
        };
        if self.phone_call {
            "Phone call".to_owned()
        } else if meet.is_empty() {
            "Video call".to_owned()
        } else {
            meet.to_owned()
        }
    }

    /// The title and notes of the owner's own copy: who booked, how to reach them, what they wrote.
    fn owner_entry(&self, cfg: &Config) -> (String, String) {
        let mut d = format!("{} with {} <{}>", self.how(), self.name, self.email);
        if !self.phone.is_empty() {
            d += &format!("\nPhone: {}", self.phone);
        }
        if !self.note.is_empty() {
            d += &format!("\n\n{}", self.note);
        }
        if !self.owner_meet().is_empty() {
            d += &format!("\n\nVideo: {}", self.owner_meet());
        }
        (format!("{}: {}", cfg.event, self.name), d)
    }

    /// The owner's entry for a CalDAV calendar: the same words as their invite, addressed to nobody.
    pub fn calendar_entry(&self, cfg: &Config, uid: &str, cancel: &str) -> String {
        let (summary, mut description) = self.owner_entry(cfg);
        description += &format!("\n\nTo cancel and free the slot: {cancel}");
        ics::entry(
            &Sender {
                prodid: &prodid(cfg),
                organizer_name: &cfg.business,
            },
            &ics::Event {
                uid,
                start: self.start,
                minutes: cfg.minutes,
                summary: &summary,
                description: &description,
                location: &self.location(true),
                organizer: "",
                attendee: "",
                for_owner: true,
            },
        )
    }

    /// The calendar invitation. `for_owner` puts the visitor's name and details in it; the visitor's copy
    /// carries none of what they typed. `attendee` is the person this copy is mailed to.
    pub fn ics(
        &self,
        cfg: &Config,
        uid: &str,
        organizer: &str,
        attendee: &str,
        for_owner: bool,
    ) -> String {
        let (summary, description) = if for_owner {
            self.owner_entry(cfg)
        } else {
            let summary = summary(cfg, self.host.as_deref());
            let description = format!(
                "{summary}\n{}\nTo change the time, use the link in the confirmation email.",
                self.how_line(cfg, Told::Email)
            );
            (summary, description)
        };
        ics::request(
            &Sender {
                prodid: &prodid(cfg),
                organizer_name: &cfg.business,
            },
            &ics::Event {
                uid,
                start: self.start,
                minutes: cfg.minutes,
                summary: &summary,
                description: &description,
                location: &self.location(for_owner),
                organizer,
                attendee,
                for_owner,
            },
        )
    }

    pub fn owner_subject(&self, cfg: &Config) -> String {
        format!("Booked: {}, {}", when_short(self.start, cfg.tz), self.name)
    }

    pub fn owner_body(&self, cfg: &Config, cancel: &str) -> String {
        let or_dash = |s: &str| {
            if s.is_empty() {
                "-".to_owned()
            } else {
                s.to_owned()
            }
        };
        format!(
            "A {} was booked.\n\n\
             When:     {}\nHow:      {}\nName:     {}\nEmail:    {}\nPhone:    {}\n\n\
             Note:\n{}\n\n-- \n{}Reply to this email to answer {} directly.{}\n\n\
             To cancel and free the slot (they are told by email): {}\n",
            cfg.event,
            when(self.start, cfg.tz),
            self.how(),
            self.name,
            self.email,
            or_dash(&self.phone),
            or_dash(&self.note),
            if self.invited {
                "It is on your Google Calendar, and Google has sent them the invite. "
            } else if self.on_calendar {
                "It is on your calendar, and their invite has been emailed. "
            } else {
                "The invite is attached. "
            },
            self.name,
            if self.phone_call {
                String::new()
            } else if self.invited && self.meet.is_empty() {
                " Google made no Meet link for it: open the event and add one, or send them a link."
                    .to_owned()
            } else if self.meet.is_empty() {
                " Send them the video link before the call.".to_owned()
            } else if self.host_meet.is_empty() {
                format!(" Their invite already has the video link: {}", self.meet)
            } else if self.on_calendar {
                // The host's link is kept out of these words: a reply to this email goes to the
                // visitor, and replies quote what they answer.
                " Their invite already has their video link. Your host link is on your calendar entry."
                    .to_owned()
            } else {
                " Their invite already has their video link. Your host link is on the attached invite."
                    .to_owned()
            },
            cancel,
        )
    }

    pub fn visitor_subject(&self, cfg: &Config) -> String {
        format!(
            "Your {} with {}: {}",
            cfg.event,
            cfg.speaker(self.host.as_deref()),
            when_short(self.start, self.zone)
        )
    }

    /// Fixed text plus the time: nothing the visitor typed is echoed back to the address they gave.
    pub fn visitor_body(&self, cfg: &Config, cancel: &str) -> String {
        let mut how = self.how_line(cfg, Told::Email);
        if self.invited {
            how += "\n\nA calendar invite from Google Calendar is on its way to this address.";
        }
        format!(
            "Hi,\n\nYour {} with {} is booked for {}.\n\n{}\n\n\
             Need to cancel or pick a different time? Use this link:\n{}\n\n-- \n{}\n{}\n",
            cfg.event,
            cfg.speaker(self.host.as_deref()),
            when(self.start, self.zone),
            how,
            cancel,
            cfg.business,
            cfg.public_url,
        )
    }
}

/// The reminder sent before a call. Fixed text, the time in the visitor's zone, and the cancel link.
pub fn reminder_subject(cfg: &Config, b: &Booked) -> String {
    format!(
        "Reminder: your {} with {}, {}",
        cfg.event,
        cfg.speaker(b.host.as_deref()),
        when_short(b.at(), b.tz(cfg.tz))
    )
}

pub fn reminder_body(cfg: &Config, b: &Booked, cancel: &str) -> String {
    format!(
        "Hi,\n\nA reminder that your {} with {} is on {}.\n\n{}\n\n\
         Need to cancel or pick a different time? Use this link:\n{cancel}\n\n-- \n{}\n{}\n",
        cfg.event,
        cfg.speaker(b.host.as_deref()),
        when(b.at(), b.tz(cfg.tz)),
        how_line(
            cfg,
            b.host.as_deref(),
            b.phone_call,
            &b.meet,
            Told::Reminder
        ),
        cfg.business,
        cfg.public_url,
    )
}

pub fn cancel_visitor_subject(cfg: &Config, b: &Booked) -> String {
    format!(
        "Cancelled: your {} with {}, {}",
        cfg.event,
        cfg.speaker(b.host.as_deref()),
        when_short(b.at(), b.tz(cfg.tz))
    )
}

pub fn cancel_visitor_body(cfg: &Config, b: &Booked) -> String {
    format!(
        "Hi,\n\nYour {} with {} on {} is cancelled.\n\nWant another time? Pick one at {}\n\n-- \n{}\n",
        cfg.event,
        cfg.speaker(b.host.as_deref()),
        when(b.at(), b.tz(cfg.tz)),
        cfg.public_url,
        cfg.business,
    )
}

pub fn cancel_owner_subject(cfg: &Config, b: &Booked) -> String {
    format!("Cancelled: {}", when_short(b.at(), cfg.tz))
}

pub fn cancel_owner_body(cfg: &Config, b: &Booked) -> String {
    format!(
        "The call on {} was cancelled from its cancel link. The slot is open again.\n\nName:  {}\nEmail: {}\n",
        when(b.at(), cfg.tz),
        b.name,
        b.email
    )
}

/// The calendar message that withdraws an emailed invitation from the calendar of `attendee`.
pub fn withdrawal(cfg: &Config, b: &Booked, organizer: &str, attendee: &str) -> String {
    ics::cancel(
        &Sender {
            prodid: &prodid(cfg),
            organizer_name: &cfg.business,
        },
        &b.uid,
        b.start,
        cfg.minutes,
        &summary(cfg, b.host.as_deref()),
        organizer,
        attendee,
    )
}

/// To the owner when the server starts and finds a call whose booking it never finished.
pub fn unfinished_subject(cfg: &Config, b: &Booked) -> String {
    format!("Please check: {}, {}", when_short(b.at(), cfg.tz), b.name)
}

pub fn unfinished_body(cfg: &Config, b: &Booked, cancel: &str) -> String {
    format!(
        "The server stopped while this {} was being booked. The time is held, but the confirmation \
         emails may not have gone out, so please check with them.\n\n\
         When:  {}\nHow:   {}\nName:  {}\nEmail: {}\n\n\
         To cancel and free the slot (they are told by email): {cancel}\n",
        cfg.event,
        when(b.at(), cfg.tz),
        if b.phone_call {
            "Phone call"
        } else {
            "Video call"
        },
        b.name,
        b.email,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, booked, config as cfg, sample_hosts};
    use serde_json::json;

    fn base() -> Request {
        Request {
            start: "2026-11-30T15:00:00Z".into(),
            name: "Ada".into(),
            email: "a@b.co".into(),
            mode: "video".into(),
            ..Default::default()
        }
    }

    const CANCEL: &str = "https://x.example/?cancel=t";

    #[test]
    fn a_reference_is_kept_only_when_it_fits_and_is_otherwise_ignored() {
        let long_enough = "x".repeat(200);
        for good in [
            "a",
            "A1._:~-",
            "campaign:42",
            "x-y_z.9~k",
            long_enough.as_str(),
        ] {
            assert!(valid_reference(good), "{good}");
        }
        let too_long = "x".repeat(201);
        for bad in [
            "",
            "has space",
            "semi;colon",
            "slash/",
            "caf\u{e9}",
            "line\n",
            "<b>",
            "a=b",
            "a,b",
            "a&b",
            too_long.as_str(),
        ] {
            assert!(!valid_reference(bad), "{bad:?}");
        }
        let c = cfg(&[]);
        let with = |reference: serde_json::Value| {
            Request {
                reference,
                ..base()
            }
            .validate(&c)
            .unwrap()
            .reference
        };
        assert_eq!(with(json!("abc-1")).as_deref(), Some("abc-1"));
        // the booking goes ahead without it, whatever was sent
        for ignored in [
            json!("bad ref"),
            json!(""),
            json!(7),
            json!(["a"]),
            json!(null),
            json!("x".repeat(201)),
        ] {
            assert_eq!(with(ignored.clone()), None, "{ignored}");
        }
        // and a request that does not mention it at all is fine
        assert_eq!(base().validate(&c).unwrap().reference, None);
        let parsed: Request = serde_json::from_str(r#"{"ref":"from-json"}"#).unwrap();
        assert_eq!(parsed.reference, json!("from-json"));
    }

    #[test]
    fn emails() {
        for good in ["a@b.co", "first.last+tag@sub.example.org"] {
            assert!(plausible_email(good), "{good}");
        }
        for bad in [
            "\"victim\"@b.co",
            "a\"@b.co",
            "",
            "a",
            "a@b",
            "@b.co",
            "a@@b.co",
            "a b@c.co",
            "a@b..co",
            "a@.b.co",
            "a@b.co.",
        ] {
            assert!(!plausible_email(bad), "{bad}");
        }
    }

    #[test]
    fn request_validation() {
        let c = cfg(&[]);
        assert!(base().validate(&c).is_ok());
        let r = Request {
            start: "x".into(),
            ..base()
        };
        assert_eq!(r.validate(&c).unwrap_err(), "time");
        let r = Request {
            mode: "phone".into(),
            ..base()
        };
        assert_eq!(r.validate(&c).unwrap_err(), "phone");
        let r = Request {
            mode: "phone".into(),
            phone: "+1 (555) 010-0199".into(),
            ..base()
        };
        assert!(r.validate(&c).unwrap().phone_call);
        let r = Request {
            name: "  ".into(),
            ..base()
        };
        assert_eq!(r.validate(&c).unwrap_err(), "name");
        let r = Request {
            email: "nope".into(),
            ..base()
        };
        assert_eq!(r.validate(&c).unwrap_err(), "email");
        let r = Request {
            note: "x".repeat(1001),
            ..base()
        };
        assert_eq!(r.validate(&c).unwrap_err(), "note");
        let r = Request {
            name: "x".repeat(121),
            ..base()
        };
        assert_eq!(r.validate(&c).unwrap_err(), "name");
        // a phone number is not kept for a video call
        let r = Request {
            phone: "5550100199".into(),
            ..base()
        };
        assert!(r.validate(&c).unwrap().phone.is_empty());
    }

    #[test]
    fn the_modes_setting_is_enforced() {
        let phone_only = cfg(&[("MODES", "phone")]);
        assert_eq!(
            base().validate(&phone_only).unwrap_err(),
            "how you would like to meet"
        );
        let r = Request {
            mode: String::new(),
            phone: "5550100199".into(),
            ..base()
        };
        assert!(r.validate(&phone_only).unwrap().phone_call);
        let video_only = cfg(&[("MODES", "video")]);
        let r = Request {
            mode: String::new(),
            ..base()
        };
        assert!(!r.validate(&video_only).unwrap().phone_call);
        let r = Request {
            mode: "phone".into(),
            phone: "5550100199".into(),
            ..base()
        };
        assert!(r.validate(&video_only).is_err());
        // with both on, the visitor must choose
        let r = Request {
            mode: String::new(),
            ..base()
        };
        assert!(r.validate(&cfg(&[])).is_err());
    }

    #[test]
    fn visitor_zone_is_parsed_and_a_bogus_one_falls_back_to_the_host() {
        let c = cfg(&[("TIMEZONE", "America/New_York")]);
        let b = Request {
            zone: "Asia/Tokyo".into(),
            ..base()
        }
        .validate(&c)
        .unwrap();
        assert_eq!(b.zone, chrono_tz::Asia::Tokyo);
        for bad in [
            "Mars/Base",
            "",
            "../../etc/passwd",
            "UTC; DROP",
            "x".repeat(500).as_str(),
        ] {
            let b = Request {
                zone: bad.into(),
                ..base()
            }
            .validate(&c)
            .unwrap();
            assert_eq!(b.zone, chrono_tz::America::New_York, "{bad}");
        }
    }

    #[test]
    fn each_side_reads_the_time_in_its_own_zone() {
        let c = cfg(&[
            ("TIMEZONE", "America/New_York"),
            ("PUBLIC_URL", "https://x.example"),
        ]);
        let b = Request {
            zone: "Asia/Tokyo".into(),
            ..base()
        }
        .validate(&c)
        .unwrap();
        // 15:00 UTC is 10:00 in New York and midnight (next day) in Tokyo
        assert_eq!(when(b.start, c.tz), "Monday, November 30 at 10:00 AM EST");
        assert!(
            b.visitor_body(&c, CANCEL)
                .contains("Tuesday, December 1 at 12:00 AM JST")
        );
        assert!(b.visitor_subject(&c).contains("Tue Dec 1, 12:00 AM JST"));
        assert!(
            b.owner_body(&c, CANCEL)
                .contains("Monday, November 30 at 10:00 AM EST")
        );
        assert!(b.owner_subject(&c).contains("Mon Nov 30, 10:00 AM EST"));
        // a booking is stored with the zone and later mail uses it
        let stored = Booked {
            start: b.start.timestamp(),
            zone: "Asia/Tokyo".into(),
            ..booked()
        };
        assert!(reminder_body(&c, &stored, CANCEL).contains("12:00 AM JST"));
        assert!(cancel_visitor_subject(&c, &stored).contains("JST"));
        assert!(cancel_owner_subject(&c, &stored).contains("EST"));
    }

    #[test]
    fn the_owner_gets_the_details_and_the_visitor_never_gets_them_back() {
        let c = cfg(&[
            ("BUSINESS_NAME", "Acme"),
            ("HOST_NAME", "Sam"),
            ("PUBLIC_URL", "https://x.example"),
        ]);
        let typed_name = "Zed Quux-Name";
        let typed_phone = "555 0100 4242";
        let typed_note = "My secret note: wire money to NOTE-MARKER";
        let mut b = Request {
            name: typed_name.into(),
            phone: typed_phone.into(),
            mode: "phone".into(),
            note: typed_note.into(),
            zone: "Europe/Paris".into(),
            ..base()
        }
        .validate(&c)
        .unwrap();
        let owner = b.owner_body(&c, CANCEL);
        assert!(
            owner.contains(typed_name)
                && owner.contains(typed_phone)
                && owner.contains("NOTE-MARKER")
        );
        let owner_ics = b
            .ics(&c, "u1@x.example", "from@x.example", "to@x.example", true)
            .replace("\r\n ", "");
        assert!(owner_ics.contains("Zed Quux-Name") && owner_ics.contains("NOTE-MARKER"));
        for phone_call in [true, false] {
            for invited in [false, true] {
                for meet in ["", "https://meet.example/abc"] {
                    b.phone_call = phone_call;
                    b.invited = invited;
                    b.meet = meet.into();
                    let everything = [
                        b.visitor_subject(&c),
                        b.visitor_body(&c, CANCEL),
                        b.event_description(&c, CANCEL),
                        b.ics(&c, "u1@x.example", "owner@x.example", "a@b.co", false)
                            .replace("\r\n ", ""),
                    ]
                    .join("\n");
                    for typed in ["Zed", "Quux", typed_phone, "NOTE-MARKER", "secret"] {
                        assert!(
                            !everything.contains(typed),
                            "{typed} leaked into {everything}"
                        );
                    }
                }
            }
        }
        // the cancel and reminder mail carry nothing typed either
        let stored = Booked {
            name: typed_name.into(),
            phone: typed_phone.into(),
            note: typed_note.into(),
            ..booked()
        };
        let later = [
            cancel_visitor_subject(&c, &stored),
            cancel_visitor_body(&c, &stored),
            reminder_subject(&c, &stored),
            reminder_body(&c, &stored, CANCEL),
        ]
        .join("\n");
        assert!(
            !later.contains("Zed")
                && !later.contains("NOTE-MARKER")
                && !later.contains(typed_phone)
        );
    }

    #[test]
    fn only_a_host_the_file_has_is_kept_and_the_visitor_reads_that_name() {
        let dir = TempDir::new("booking-host");
        let s = sample_hosts(&dir);
        let c = cfg(&[
            ("HOST_NAME", "Sam"),
            ("HOSTS_FILE", s.hosts.as_str()),
            ("PHOTOS_DIR", s.photos.as_str()),
        ]);
        let with = |host: serde_json::Value| Request { host, ..base() }.validate(&c).unwrap();
        assert_eq!(with(json!("alex")).host.as_deref(), Some("alex"));
        // anything else is left out, and the booking is made all the same
        for ignored in [
            json!("nobody"),
            json!("Alex"),
            json!(" alex"),
            json!(5),
            json!(null),
            json!(["alex"]),
            json!({"key": "alex"}),
            json!(""),
        ] {
            assert_eq!(with(ignored.clone()).host, None, "{ignored}");
        }
        // the words the visitor reads name the host; without one they name HOST_NAME as before
        let b = with(json!("alex"));
        assert_eq!(
            summary(&c, b.host.as_deref()),
            "30-minute call with Alex Example"
        );
        assert_eq!(summary(&c, None), "30-minute call with Sam");
        assert!(
            b.visitor_subject(&c)
                .starts_with("Your 30-minute call with Alex Example: ")
        );
        assert!(
            b.visitor_body(&c, CANCEL)
                .contains("Your 30-minute call with Alex Example is booked")
        );
        assert!(
            b.event_description(&c, CANCEL)
                .starts_with("Your 30-minute call with Alex Example.\n")
        );
        assert!(
            b.ics(&c, "u@x.example", "o@x.example", "a@b.co", false)
                .contains("SUMMARY:30-minute call with Alex Example\r\n")
        );
        // the owner's own mail is about the visitor, and does not change
        assert_eq!(b.owner_subject(&c), with(json!(null)).owner_subject(&c));
        assert_eq!(
            b.owner_body(&c, CANCEL),
            with(json!(null)).owner_body(&c, CANCEL)
        );
        // later mail follows the key that was stored; a host the file has since lost falls back
        let stored = Booked {
            host: Some("alex".into()),
            ..booked()
        };
        for text in [
            reminder_subject(&c, &stored),
            reminder_body(&c, &stored, CANCEL),
            cancel_visitor_subject(&c, &stored),
            cancel_visitor_body(&c, &stored),
        ] {
            assert!(
                text.contains("Alex Example") && !text.contains("Sam"),
                "{text}"
            );
        }
        let lost = Booked {
            host: Some("gone".into()),
            ..booked()
        };
        assert!(reminder_subject(&c, &lost).contains("with Sam,"));
        assert!(
            withdrawal(&c, &stored, "o@x.example", "a@b.co")
                .contains("SUMMARY:Cancelled: 30-minute call with Alex Example")
        );
    }

    #[test]
    fn header_injection_is_flattened() {
        let c = cfg(&[]);
        let b = Request {
            name: "Ada\r\nBcc: x@y.z".into(),
            note: "hi\r\nBcc: q@q.q\u{7}".into(),
            ..base()
        }
        .validate(&c)
        .unwrap();
        assert!(!b.name.contains('\n') && !b.name.contains('\r'));
        assert!(!b.owner_subject(&c).contains('\r') && !b.owner_subject(&c).contains('\n'));
        assert!(!b.note.contains('\r') && !b.note.contains('\u{7}'));
        // an email with a newline in it is not an email
        assert_eq!(
            Request {
                email: "a@b.co\r\nBcc: x@y.z".into(),
                ..base()
            }
            .validate(&c)
            .unwrap_err(),
            "email"
        );
    }

    #[test]
    fn honeypot() {
        assert!(!base().is_bot());
        assert!(
            Request {
                website: "http://spam".into(),
                ..base()
            }
            .is_bot()
        );
    }

    #[test]
    fn ics_is_escaped_folded_and_private_for_visitor() {
        let c = cfg(&[
            ("BUSINESS_NAME", "Acme"),
            ("PUBLIC_URL", "https://book.example.com"),
            ("TIMEZONE", "America/New_York"),
        ]);
        let mut b = Request {
            name: "Ada; Lovelace, Esq".into(),
            note: "line1\nline2 ".repeat(20),
            ..base()
        }
        .validate(&c)
        .unwrap();
        let owner = b.ics(
            &c,
            "u1@book.example.com",
            "book@example.com",
            "owner@example.com",
            true,
        );
        assert!(owner.contains("SUMMARY:30-minute call: Ada\\; Lovelace\\, Esq"));
        assert!(
            owner.contains("METHOD:REQUEST")
                && owner.contains("PRODID:-//openslot//book.example.com//EN")
        );
        assert!(
            owner
                .replace("\r\n ", "")
                .contains("PARTSTAT=ACCEPTED;RSVP=FALSE:mailto:owner@example.com")
        );
        assert!(
            owner.contains("DTSTART:20261130T150000Z") && owner.contains("DTEND:20261130T153000Z")
        );
        assert!(owner.split("\r\n").all(|l| l.len() <= 75));
        let visitor = b.ics(
            &c,
            "u1@book.example.com",
            "owner@example.com",
            "a@b.co",
            false,
        );
        assert!(!visitor.contains("Ada") && !visitor.contains("line1"));
        let unfolded = visitor.replace("\r\n ", "");
        assert!(unfolded.contains("ORGANIZER;CN=\"Acme\":mailto:owner@example.com"));
        assert!(
            unfolded.contains("PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:a@b.co")
                && unfolded.contains("SEQUENCE:0")
        );
        assert!(visitor.split("\r\n").all(|l| l.len() <= 75));
        // no video link yet: the visitor is told one will be emailed, and the invite says "Video call"
        assert!(
            b.visitor_body(&c, CANCEL)
                .contains("will email you a video link")
        );
        assert!(visitor.contains("LOCATION:Video call"));
        // with a link, it is in the visitor's email and invite, and the owner is told it was sent
        b.meet = "https://meet.google.com/abc-defg-hij".into();
        assert!(
            b.visitor_body(&c, CANCEL)
                .contains("https://meet.google.com/abc-defg-hij")
        );
        assert!(
            b.ics(&c, "u", "o@x.co", "a@b.co", false)
                .contains("LOCATION:https://meet.google.com/abc-defg-hij")
        );
        assert!(
            b.owner_body(&c, CANCEL)
                .contains("already has the video link")
        );
        // when Google holds the event: both are told, no attachment is promised, and the event text is fixed
        b.invited = true;
        assert!(
            b.visitor_body(&c, CANCEL)
                .contains("invite from Google Calendar is on its way")
        );
        let o = b.owner_body(&c, CANCEL);
        assert!(o.contains("on your Google Calendar") && !o.contains("invite is attached"));
        assert!(b.event_description(&c, CANCEL).contains(CANCEL));
        b.meet.clear();
        assert!(
            b.owner_body(&c, CANCEL)
                .contains("Google made no Meet link")
        );
        b.invited = false;
        // a phone call never carries the link
        b.phone_call = true;
        assert!(
            b.visitor_body(&c, CANCEL)
                .contains("call you at the number")
        );
        assert!(
            b.ics(&c, "u", "o@x.co", "a@b.co", false)
                .contains("LOCATION:Phone call")
        );
        // a withdrawn invite names the same event
        let stored = Booked {
            start: b.start.timestamp(),
            uid: "u1@book.example.com".into(),
            ..booked()
        };
        let gone = withdrawal(&c, &stored, "owner@example.com", "a@b.co");
        assert!(
            gone.contains("SUMMARY:Cancelled: 30-minute call with Acme"),
            "{gone}"
        );
        assert!(
            gone.contains("METHOD:CANCEL")
                && gone.contains("UID:u1@book.example.com")
                && gone.contains("SEQUENCE:1")
        );
        assert!(
            gone.contains("STATUS:CANCELLED")
                && gone.contains("DTSTART:20261130T150000Z")
                && gone.contains("DTEND:20261130T153000Z")
        );
    }

    #[test]
    fn nothing_of_the_old_owner_is_baked_in() {
        let c = cfg(&[
            ("BUSINESS_NAME", "Zebra Ltd"),
            ("EVENT_NAME", "Intro chat"),
            ("HOST_NAME", "Pat"),
        ]);
        let b = base().validate(&c).unwrap();
        let body = b.visitor_body(&c, CANCEL);
        assert!(body.contains("Intro chat with Pat") && body.contains("Zebra Ltd"));
    }
}
