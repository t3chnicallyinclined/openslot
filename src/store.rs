//! The one small file that remembers booked calls, and the cancel tokens.
//!
//! A JSON array, rewritten whole (temp file, then rename) on each change. Calls more than a week past
//! are dropped when the next booking is added.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Booked {
    /// Start of the call, Unix seconds.
    pub start: i64,
    pub email: String,
    pub name: String,
    /// The secret in the cancel link: 128 random bits as hex.
    #[serde(default)]
    pub token: String,
    /// The Google Calendar event, when Google holds the invite; removed with the booking.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub event: String,
    /// The UID of the emailed invitation, so a cancellation can withdraw it from both calendars.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uid: String,
    /// The visitor's time zone (an IANA name), so later emails use their clock.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub zone: String,
    /// The reminder has been sent (or was never due).
    #[serde(default, skip_serializing_if = "is_false")]
    pub reminded: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub phone_call: bool,
    /// The standing or Google video link, for the reminder.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub meet: String,
    /// Kept only when the server has no email and no Google, so the owner can read them in this file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phone: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

pub struct Taken {
    path: PathBuf,
    list: Vec<Booked>,
}

/// Compares two secrets without stopping at the first difference.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// What a cancel token looks like: 32 hex digits. Anything else cannot match.
pub fn token_shape(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 128 random bits as hex, from the operating system.
pub fn new_token() -> Result<String, getrandom::Error> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl Taken {
    /// A missing file is an empty list. A file that exists but cannot be read is an error: starting
    /// with an empty list would let the next booking overwrite every call on record.
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let list = match std::fs::read(&path) {
            Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Vec::new(),
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                format!(
                    "{} is not a bookings file ({e}); move it aside to start fresh",
                    path.display()
                )
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Ok(Self { path, list })
    }

    /// Every booked start, Unix seconds.
    pub fn starts(&self) -> Vec<i64> {
        self.list.iter().map(|b| b.start).collect()
    }

    pub fn upcoming(&self, now: i64) -> usize {
        self.list.iter().filter(|b| b.start > now).count()
    }

    /// An upcoming call already booked with this email.
    pub fn has_upcoming(&self, email: &str, now: i64) -> bool {
        self.list
            .iter()
            .any(|b| b.start > now && b.email.eq_ignore_ascii_case(email))
    }

    fn save(&self) -> std::io::Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension("json.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&serde_json::to_vec(&self.list).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &self.path)
    }

    pub fn add(&mut self, booked: Booked, now: i64) -> std::io::Result<()> {
        // Calls more than a week past are dropped: nothing older needs to be remembered.
        self.list.retain(|b| b.start > now - 7 * 86_400);
        self.list.push(Booked {
            email: booked.email.to_ascii_lowercase(),
            ..booked
        });
        self.save()
    }

    fn position(&self, token: &str, now: i64) -> Option<usize> {
        if !token_shape(token) {
            return None;
        }
        // Every entry is compared, so the time taken does not say how close a guess was.
        let mut found = None;
        for (i, b) in self.list.iter().enumerate() {
            if ct_eq(&b.token, token) && b.start > now {
                found = Some(i);
            }
        }
        found
    }

    /// The upcoming call a cancel link points at.
    pub fn by_token(&self, token: &str, now: i64) -> Option<&Booked> {
        self.position(token, now).map(|i| &self.list[i])
    }

    /// Frees the slot. The removal stands in memory even if the file can't be rewritten.
    pub fn cancel(&mut self, token: &str, now: i64) -> Option<Booked> {
        let i = self.position(token, now)?;
        let gone = self.list.remove(i);
        if let Err(e) = self.save() {
            tracing::error!(error = %e, outcome = "persist_failed", "cancel");
        }
        Some(gone)
    }

    /// Calls that start within `hours` and have not had their reminder.
    pub fn due_reminders(&self, now: i64, hours: i64) -> Vec<Booked> {
        if hours <= 0 {
            return Vec::new();
        }
        self.list
            .iter()
            .filter(|b| !b.reminded && b.start > now && b.start - now <= hours * 3600)
            .cloned()
            .collect()
    }

    /// Records (or undoes) that a reminder went out, so a restart does not send it again.
    pub fn set_reminded(&mut self, token: &str, value: bool) {
        if let Some(b) = self.list.iter_mut().find(|b| ct_eq(&b.token, token)) {
            b.reminded = value;
            if let Err(e) = self.save() {
                tracing::error!(error = %e, outcome = "persist_failed", "reminder");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOK: &str = "0123456789abcdef0123456789abcdef";

    fn booked(start: i64, email: &str, token: &str) -> Booked {
        Booked {
            start,
            email: email.into(),
            name: "Ada".into(),
            token: token.into(),
            event: String::new(),
            uid: String::new(),
            zone: String::new(),
            reminded: false,
            phone_call: false,
            meet: String::new(),
            phone: String::new(),
            note: String::new(),
        }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("openslot-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn taken_slots_persist_and_cancel_frees_them() {
        let d = dir("store");
        let path = d.join("bookings.json");
        let now = 1_000_000;
        let start = now + 3600;
        let mut t = Taken::load(path.clone()).unwrap();
        t.add(booked(start, "Ada@Example.com", TOK), now).unwrap();
        let mut t = Taken::load(path.clone()).unwrap();
        assert_eq!(t.starts(), vec![start]);
        assert!(t.has_upcoming("ada@example.com", now) && !t.has_upcoming("bob@example.com", now));
        // wrong token, empty token, a guess of the right length and past calls do nothing
        assert!(t.cancel("nope", now).is_none() && t.cancel("", now).is_none());
        assert!(t.cancel("0123456789abcdef0123456789abcdee", now).is_none());
        assert!(t.by_token(TOK, start + 1).is_none());
        assert_eq!(t.by_token(TOK, now).unwrap().name, "Ada");
        assert_eq!(t.cancel(TOK, now).unwrap().name, "Ada");
        assert!(Taken::load(path).unwrap().starts().is_empty());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn old_calls_are_dropped_on_the_next_booking() {
        let d = dir("old");
        let mut t = Taken::load(d.join("b.json")).unwrap();
        let now = 10_000_000;
        t.add(
            booked(now - 8 * 86_400, "a@b.co", "a".repeat(32).as_str()),
            now - 9 * 86_400,
        )
        .unwrap();
        t.add(booked(now + 100, "c@d.co", TOK), now).unwrap();
        assert_eq!(t.starts(), vec![now + 100]);
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_damaged_file_is_an_error_not_an_empty_list() {
        let d = dir("bad");
        let path = d.join("bookings.json");
        std::fs::write(&path, b"{not json").unwrap();
        let err = Taken::load(path.clone()).err().unwrap();
        assert!(
            err.contains("bookings.json") && err.contains("not a bookings file"),
            "{err}"
        );
        std::fs::write(&path, b"  \n").unwrap();
        assert!(Taken::load(path).is_ok());
        assert!(Taken::load(d.join("missing.json")).is_ok());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn the_file_holds_only_what_it_needs() {
        let d = dir("shape");
        let path = d.join("b.json");
        let mut t = Taken::load(path.clone()).unwrap();
        t.add(booked(2_000_000, "a@b.co", TOK), 1_000_000).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            format!(r#"[{{"start":2000000,"email":"a@b.co","name":"Ada","token":"{TOK}"}}]"#)
        );
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn reminders_are_picked_once_inside_the_window() {
        let d = dir("remind");
        let path = d.join("b.json");
        let now = 5_000_000;
        let mut t = Taken::load(path.clone()).unwrap();
        let t1 = "1".repeat(32);
        let t2 = "2".repeat(32);
        let t3 = "3".repeat(32);
        t.add(booked(now + 2 * 3600, "a@b.co", &t1), now).unwrap(); // inside 24 h
        t.add(booked(now + 30 * 3600, "b@b.co", &t2), now).unwrap(); // outside
        t.add(
            Booked {
                reminded: true,
                ..booked(now + 3600, "c@b.co", &t3)
            },
            now,
        )
        .unwrap(); // already sent
        t.add(booked(now - 60, "d@b.co", &"4".repeat(32)), now - 3600)
            .unwrap(); // already started
        let due = t.due_reminders(now, 24);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].email, "a@b.co");
        assert!(t.due_reminders(now, 0).is_empty());
        // later, the second call comes into the window and the first has started
        let later = t.due_reminders(now + 7 * 3600, 24);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].email, "b@b.co");
        // marking is stored: a restart does not send it again
        t.set_reminded(&t1, true);
        let t = Taken::load(path).unwrap();
        assert!(t.due_reminders(now, 24).is_empty());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn tokens_are_128_bits_and_compare_exactly() {
        let a = new_token().unwrap();
        let b = new_token().unwrap();
        assert_eq!(a.len(), 32);
        assert!(token_shape(&a) && a != b);
        assert!(ct_eq(&a, &a) && !ct_eq(&a, &b) && !ct_eq(&a, &a[..31]));
        assert!(!token_shape("short") && !token_shape(&"g".repeat(32)));
    }
}

#[cfg(test)]
pub mod tests_support {
    use super::Booked;

    /// A booked call on 2026-11-30 at 15:00 UTC, with nothing optional set.
    pub fn booked() -> Booked {
        Booked {
            start: 1_796_050_800,
            email: "a@b.co".into(),
            name: "Ada".into(),
            token: "0123456789abcdef0123456789abcdef".into(),
            event: String::new(),
            uid: String::new(),
            zone: String::new(),
            reminded: false,
            phone_call: false,
            meet: String::new(),
            phone: String::new(),
            note: String::new(),
        }
    }
}
