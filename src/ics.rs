//! iCalendar (RFC 5545) invitations and cancellations. Mail programs show these as an invite and put
//! the call on the calendar.

use chrono::{DateTime, Duration, Utc};

/// Who is sending, for the `PRODID` and the organiser's display name.
pub struct Sender<'a> {
    pub prodid: &'a str,
    pub organizer_name: &'a str,
}

pub struct Event<'a> {
    pub uid: &'a str,
    pub start: DateTime<Utc>,
    pub minutes: i64,
    pub summary: &'a str,
    pub description: &'a str,
    pub location: &'a str,
    pub organizer: &'a str,
    pub attendee: &'a str,
    /// The owner's copy needs no answer; the visitor's asks for one.
    pub for_owner: bool,
}

/// RFC 5545 text escaping. Other control characters are dropped.
fn text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// A parameter value that may not hold `"`, `;`, `:` or `,`: those are removed and the rest quoted.
fn cn(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | ';' | ':' | ','))
        .collect();
    format!("\"{clean}\"")
}

/// RFC 5545 lines are at most 75 octets; longer ones are folded with CRLF + space.
fn fold(line: &str) -> String {
    let mut out = String::new();
    let mut len = 0;
    for c in line.chars() {
        let n = c.len_utf8();
        if len + n > 74 {
            out.push_str("\r\n ");
            len = 1;
        }
        out.push(c);
        len += n;
    }
    out
}

fn stamp(t: DateTime<Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

fn join(lines: &[String]) -> String {
    lines
        .iter()
        .map(|l| fold(l))
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n"
}

/// The invitation (`METHOD:REQUEST`).
pub fn request(who: &Sender, ev: &Event) -> String {
    let end = ev.start + Duration::minutes(ev.minutes);
    let attendee = if ev.for_owner {
        format!(
            "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=ACCEPTED;RSVP=FALSE:mailto:{}",
            ev.attendee
        )
    } else {
        format!(
            "ATTENDEE;CUTYPE=INDIVIDUAL;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{}",
            ev.attendee
        )
    };
    join(&[
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{}", who.prodid),
        "METHOD:REQUEST".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", ev.uid),
        "SEQUENCE:0".to_owned(),
        format!("DTSTAMP:{}", stamp(Utc::now())),
        format!("DTSTART:{}", stamp(ev.start)),
        format!("DTEND:{}", stamp(end)),
        format!("SUMMARY:{}", text(ev.summary)),
        format!("DESCRIPTION:{}", text(ev.description)),
        format!("LOCATION:{}", text(ev.location)),
        format!(
            "ORGANIZER;CN={}:mailto:{}",
            cn(who.organizer_name),
            ev.organizer
        ),
        attendee,
        "STATUS:CONFIRMED".to_owned(),
        "TRANSP:OPAQUE".to_owned(),
        "END:VEVENT".to_owned(),
        "END:VCALENDAR".to_owned(),
    ])
}

/// The owner's own calendar entry, as kept on a CalDAV calendar. It has no `METHOD`, organiser or
/// attendee: it is an entry, not an invitation, so the calendar server has nobody to write to.
pub fn entry(who: &Sender, ev: &Event) -> String {
    let end = ev.start + Duration::minutes(ev.minutes);
    join(&[
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{}", who.prodid),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", ev.uid),
        "SEQUENCE:0".to_owned(),
        format!("DTSTAMP:{}", stamp(Utc::now())),
        format!("DTSTART:{}", stamp(ev.start)),
        format!("DTEND:{}", stamp(end)),
        format!("SUMMARY:{}", text(ev.summary)),
        format!("DESCRIPTION:{}", text(ev.description)),
        format!("LOCATION:{}", text(ev.location)),
        "STATUS:CONFIRMED".to_owned(),
        "TRANSP:OPAQUE".to_owned(),
        "END:VEVENT".to_owned(),
        "END:VCALENDAR".to_owned(),
    ])
}

/// Withdraws an emailed invitation (`METHOD:CANCEL`): the mail program removes the call from the calendar.
pub fn cancel(
    who: &Sender,
    uid: &str,
    start: i64,
    minutes: i64,
    summary: &str,
    organizer: &str,
    attendee: &str,
) -> String {
    let at = DateTime::from_timestamp(start, 0).unwrap_or_default();
    join(&[
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        format!("PRODID:{}", who.prodid),
        "METHOD:CANCEL".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{uid}"),
        "SEQUENCE:1".to_owned(),
        format!("DTSTAMP:{}", stamp(Utc::now())),
        format!("DTSTART:{}", stamp(at)),
        format!("DTEND:{}", stamp(at + Duration::minutes(minutes))),
        format!("SUMMARY:{}", text(&format!("Cancelled: {summary}"))),
        format!("ORGANIZER;CN={}:mailto:{organizer}", cn(who.organizer_name)),
        format!("ATTENDEE:mailto:{attendee}"),
        "STATUS:CANCELLED".to_owned(),
        "END:VEVENT".to_owned(),
        "END:VCALENDAR".to_owned(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_escaped_and_control_characters_cannot_add_lines() {
        assert_eq!(text("a;b,c\\d\ne"), "a\\;b\\,c\\\\d\\ne");
        assert_eq!(
            text("x\r\nATTENDEE:mailto:evil@x.y"),
            "x \\nATTENDEE:mailto:evil@x.y" // the line break is escaped text, not a new property
        );
        assert_eq!(cn("Acme; \"Co\": ok,"), "\"Acme Co ok\"");
    }

    #[test]
    fn a_calendar_entry_invites_nobody() {
        let ev = Event {
            uid: "u1@book.example.com",
            start: DateTime::from_timestamp(1_796_050_800, 0).unwrap(),
            minutes: 30,
            summary: "Call: Ada",
            description: "Video call with Ada <ada@example.com>",
            location: "Video call",
            organizer: "owner@example.com",
            attendee: "ada@example.com",
            for_owner: true,
        };
        let who = Sender {
            prodid: "-//openslot//book.example.com//EN",
            organizer_name: "Acme",
        };
        let e = entry(&who, &ev);
        assert!(e.starts_with("BEGIN:VCALENDAR\r\n") && e.ends_with("END:VCALENDAR\r\n"));
        assert!(e.contains("UID:u1@book.example.com\r\n") && e.contains("SUMMARY:Call: Ada\r\n"));
        assert!(
            e.contains("DTSTART:20261130T150000Z\r\n") && e.contains("DTEND:20261130T153000Z\r\n")
        );
        for absent in ["METHOD", "ORGANIZER", "ATTENDEE"] {
            assert!(!e.contains(absent), "{absent}");
        }
        // the invitation for the same call does carry them
        assert!(request(&who, &ev).contains("METHOD:REQUEST"));
    }

    #[test]
    fn long_lines_fold_at_75_octets_without_splitting_characters() {
        let line = format!("DESCRIPTION:{}", "é".repeat(80));
        let folded = fold(&line);
        assert!(folded.split("\r\n").all(|l| l.len() <= 75));
        assert_eq!(folded.replace("\r\n ", ""), line);
    }
}
