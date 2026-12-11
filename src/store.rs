//! The one small file that remembers booked calls, and the cancel tokens.
//!
//! A JSON array, rewritten whole on each change: a temporary file is written and synced, then renamed
//! over the old one. The list in memory changes only after the file has, so the two never disagree about
//! which calls are booked. Reading never waits for the disk.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    /// The slot is held but the emails have not all gone out yet. Cleared within seconds; one still set
    /// when the server starts means it stopped in between, and the owner is told to check.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pending: bool,
    /// The public id of the booking in the bookings API: it says nothing about the cancel token.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// The reference the page was opened with (`?ref=`), for the bookings API and the Slack notice only.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The key of the host whose link the page was opened from (`?host=`): named on the booking, in
    /// the bookings API and in the Slack notice, and kept on the marker of a cancelled call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// When the booking last changed in a way a client of the bookings API should see: it was finished,
    /// or cancelled. Unix seconds, except that no two changes share a stamp (see `next_stamp`). Calls
    /// from before this was kept have 0 and are not listed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub updated_at: i64,
    /// The call was cancelled. Only what the bookings API reports is kept (the time, the id, the
    /// reference); the visitor's details are gone.
    #[serde(default, skip_serializing_if = "is_false")]
    pub canceled: bool,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// The id a booking is known by in the bookings API: derived from its cancel token (or, for a call that
/// has none, from its time and address), so it is the same after a restart and cannot be turned back
/// into the token.
fn derive_id(b: &Booked) -> String {
    let seed = if b.token.is_empty() {
        format!("{}:{}", b.start, b.email)
    } else {
        b.token.clone()
    };
    let digest = Sha256::digest(format!("openslot-booking:{seed}").as_bytes());
    digest.iter().take(16).map(|x| format!("{x:02x}")).collect()
}

/// The stamp for a change made at `now`: the time, or one more than the newest stamp on record if that
/// is later. Every change gets a stamp of its own, so a client that asks again from the last stamp it
/// was given can never miss a change that happened in the same second.
fn next_stamp(list: &[Booked], now: i64) -> i64 {
    let newest = list.iter().map(|b| b.updated_at).max().unwrap_or(0);
    now.max(newest + 1)
}

impl Booked {
    pub fn at(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(self.start, 0).unwrap_or_default()
    }

    /// The visitor's zone, or `host` if none was stored.
    pub fn tz(&self, host: Tz) -> Tz {
        self.zone.parse().unwrap_or(host)
    }
}

/// How long a finished call stays in the file.
const RETAIN_SECS: i64 = 7 * 86_400;

/// The address reduced to the inbox it reaches, for the one-upcoming-call check only (never for sending):
/// lower case, quotes and a `+tag` removed, and for Gmail the dots dropped and `googlemail.com` read as
/// `gmail.com`.
pub fn canonical_email(email: &str) -> String {
    let e = email.trim().replace('"', "").to_lowercase();
    let Some((local, domain)) = e.rsplit_once('@') else {
        return e;
    };
    let local = local.split('+').next().unwrap_or(local);
    if matches!(domain, "gmail.com" | "googlemail.com") {
        format!("{}@gmail.com", local.replace('.', ""))
    } else {
        format!("{local}@{domain}")
    }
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

/// Every booked start in `list`, Unix seconds. A cancelled call's time is free again.
pub fn starts(list: &[Booked]) -> Vec<i64> {
    list.iter()
        .filter(|b| !b.canceled)
        .map(|b| b.start)
        .collect()
}

/// An upcoming call already booked by this person. Addresses that reach the same inbox (`+tag`, dots
/// and the googlemail spelling for Gmail) count as the same person.
pub fn has_upcoming(list: &[Booked], email: &str, now: i64) -> bool {
    let who = canonical_email(email);
    list.iter()
        .any(|b| !b.canceled && b.start > now && canonical_email(&b.email) == who)
}

/// The upcoming call a cancel token points at.
fn position(list: &[Booked], token: &str, now: i64) -> Option<usize> {
    if !token_shape(token) {
        return None;
    }
    // Every entry is compared, so the time taken does not say how close a guess was.
    let mut found = None;
    for (i, b) in list.iter().enumerate() {
        if ct_eq(&b.token, token) && b.start > now && !b.canceled {
            found = Some(i);
        }
    }
    found
}

/// What the bookings API may be asked for in one answer.
pub const API_PAGE: usize = 500;

/// The calls changed after `since`, oldest change first, at most `limit` of them, and whether more are
/// waiting. A call still being booked is not listed until it is finished. Every change has a stamp of
/// its own (`next_stamp`), so a client that asks again from the last stamp it was given misses nothing.
pub fn changed_since(list: &[Booked], since: i64, limit: usize) -> (Vec<Booked>, bool) {
    let mut rows: Vec<&Booked> = list
        .iter()
        .filter(|b| !b.pending && b.updated_at > since)
        .collect();
    rows.sort_by_key(|b| b.updated_at);
    let more = rows.len() > limit;
    rows.truncate(limit);
    (rows.into_iter().cloned().collect(), more)
}

/// Writes the whole file: a temporary file, synced, then renamed into place.
fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    // The rename itself survives a power cut only once the folder is synced. Some filesystems refuse
    // to sync a folder; the file is in place either way, so that is not a failed save.
    #[cfg(unix)]
    {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
        if let Ok(d) = std::fs::File::open(dir.unwrap_or(Path::new("."))) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

pub struct Taken {
    path: PathBuf,
    /// Held for a moment at a time, never across an `await` or a disk write.
    list: Arc<Mutex<Vec<Booked>>>,
    /// One change at a time, held until that change is on disk.
    writer: Arc<tokio::sync::Mutex<()>>,
    /// Kept open (and locked) for as long as the server runs, so a second copy cannot use the same file.
    _lock: Option<std::fs::File>,
}

fn read_list(list: &Mutex<Vec<Booked>>) -> MutexGuard<'_, Vec<Booked>> {
    list.lock().unwrap_or_else(|e| e.into_inner())
}

impl Taken {
    /// Reads the file without claiming it (for `openslot check`). A missing file is an empty list. A
    /// file that exists but cannot be read is an error: starting with an empty list would let the next
    /// booking overwrite every call on record.
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let mut list: Vec<Booked> = match std::fs::read(&path) {
            Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Vec::new(),
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                format!(
                    "{} is not a bookings file ({e}); move it aside to start fresh",
                    path.display()
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        // calls written before ids were kept get theirs now (the same one every time)
        for b in list.iter_mut().filter(|b| b.id.is_empty()) {
            b.id = derive_id(b);
        }
        Ok(Self {
            path,
            list: Arc::new(Mutex::new(list)),
            writer: Arc::default(),
            _lock: None,
        })
    }

    /// Reads the file and claims it for this process: two servers writing one file would each undo the
    /// other's bookings, so the second one refuses to start.
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let lock_path = path.with_extension("json.lock");
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("cannot create {}: {e}", lock_path.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(format!(
                    "{} is in use by another openslot; two servers must not share one bookings file",
                    path.display()
                ));
            }
            // A filesystem with no locks (some network shares): run without the guard.
            Err(std::fs::TryLockError::Error(e)) => {
                tracing::warn!(error = %e, "the bookings file could not be locked; make sure only one server uses it");
            }
        }
        Ok(Self {
            _lock: Some(lock),
            ..Self::load(path)?
        })
    }

    fn list(&self) -> MutexGuard<'_, Vec<Booked>> {
        read_list(&self.list)
    }

    /// Every booked start, Unix seconds.
    pub fn starts(&self) -> Vec<i64> {
        starts(&self.list())
    }

    pub fn upcoming(&self, now: i64) -> usize {
        self.list()
            .iter()
            .filter(|b| !b.canceled && b.start > now)
            .count()
    }

    /// The calls changed after `since` (see `changed_since`).
    pub fn changed_since(&self, since: i64, limit: usize) -> (Vec<Booked>, bool) {
        changed_since(&self.list(), since, limit)
    }

    /// The upcoming call a cancel link points at.
    pub fn by_token(&self, token: &str, now: i64) -> Option<Booked> {
        let list = self.list();
        position(&list, token, now).map(|i| list[i].clone())
    }

    /// Calls that start within `hours` and have not had their reminder.
    pub fn due_reminders(&self, now: i64, hours: i64) -> Vec<Booked> {
        if hours <= 0 {
            return Vec::new();
        }
        self.list()
            .iter()
            .filter(|b| {
                !b.canceled && !b.reminded && b.start > now && b.start - now <= hours * 3600
            })
            .cloned()
            .collect()
    }

    /// Upcoming calls whose booking was never finished (see `Booked::pending`).
    pub fn unfinished(&self, now: i64) -> Vec<Booked> {
        self.list()
            .iter()
            .filter(|b| !b.canceled && b.pending && b.start > now)
            .cloned()
            .collect()
    }

    /// The one way the list changes. `f` edits a copy; if it returns `Ok`, the copy is written to the
    /// file and then becomes the list. If the write fails the list stays as it was, unless `keep` is
    /// set (for small notes on a booking that are better remembered until the next restart than lost).
    ///
    /// The write and the swap finish even if the caller stops waiting, so a dropped request cannot
    /// leave the file and the list different.
    async fn commit<R, E>(
        &self,
        keep: bool,
        f: impl FnOnce(&mut Vec<Booked>) -> Result<R, E>,
    ) -> io::Result<Result<R, E>> {
        let one_at_a_time = self.writer.clone().lock_owned().await;
        let mut next = self.list().clone();
        let out = match f(&mut next) {
            Ok(out) => out,
            Err(refused) => return Ok(Err(refused)),
        };
        let bytes = serde_json::to_vec(&next).map_err(io::Error::other)?;
        let (path, list) = (self.path.clone(), self.list.clone());
        tokio::task::spawn_blocking(move || {
            let _one_at_a_time = one_at_a_time;
            let saved = write_file(&path, &bytes);
            if saved.is_ok() || keep {
                *read_list(&list) = next;
            }
            saved
        })
        .await
        .map_err(io::Error::other)??;
        Ok(Ok(out))
    }

    /// Books a call if `check` (given every call on record) allows it. An `Err` from the disk means
    /// nothing was booked.
    pub async fn reserve<E>(
        &self,
        booked: Booked,
        now: i64,
        check: impl FnOnce(&[Booked]) -> Result<(), E>,
    ) -> io::Result<Result<(), E>> {
        self.commit(false, |list| {
            // Calls more than a week past are dropped: nothing older needs to be remembered.
            list.retain(|b| b.start > now - RETAIN_SECS);
            check(list)?;
            let mut held = Booked {
                email: booked.email.to_ascii_lowercase(),
                updated_at: next_stamp(list, now),
                ..booked
            };
            if held.id.is_empty() {
                held.id = derive_id(&held);
            }
            list.push(held);
            Ok(())
        })
        .await
    }

    /// Frees the slot. The call stays on record as cancelled, with nothing of the visitor's but its time,
    /// id, reference and host; what it was is handed back. An `Err` from the disk means the call is still
    /// booked.
    pub async fn cancel(&self, token: &str, now: i64) -> io::Result<Option<Booked>> {
        let gone = self
            .commit(false, |list| {
                let i = position(list, token, now).ok_or(())?;
                let was = list[i].clone();
                list[i] = Booked {
                    start: was.start,
                    id: was.id.clone(),
                    reference: was.reference.clone(),
                    host: was.host.clone(),
                    updated_at: next_stamp(list, now),
                    canceled: true,
                    ..Booked::default()
                };
                Ok::<Booked, ()>(was)
            })
            .await?;
        Ok(gone.ok())
    }

    /// The booking under `token` is finished (its emails are out): it stops being held back and, from
    /// this moment, is there for the bookings API. False if it is gone.
    pub async fn finish(&self, token: &str, now: i64) -> bool {
        let done = self
            .commit(true, |list| {
                let i = list
                    .iter()
                    .position(|b| !b.canceled && ct_eq(&b.token, token))
                    .ok_or(())?;
                let at = next_stamp(list, now);
                list[i].pending = false;
                list[i].updated_at = at;
                Ok::<(), ()>(())
            })
            .await;
        match done {
            Ok(done) => done.is_ok(),
            Err(e) => {
                tracing::error!(error = %e, outcome = "persist_failed", "update");
                true
            }
        }
    }

    /// Takes a call that was never finished off the list altogether, as if it had not been held. For a
    /// booking nobody could be told about: no one has been told it existed, so there is nothing to cancel.
    pub async fn release(&self, token: &str) -> io::Result<()> {
        let _ = self
            .commit(false, |list| {
                let i = position(list, token, 0).ok_or(())?;
                list.remove(i);
                Ok::<(), ()>(())
            })
            .await?;
        Ok(())
    }

    /// Changes one booking in place (found by its token). False if it is gone. A change that cannot be
    /// written is logged and kept in memory.
    pub async fn update(&self, token: &str, f: impl FnOnce(&mut Booked)) -> bool {
        let found = self
            .commit(true, |list| {
                list.iter_mut()
                    .find(|b| !b.canceled && ct_eq(&b.token, token))
                    .map(f)
                    .ok_or(())
            })
            .await;
        match found {
            Ok(found) => found.is_ok(),
            Err(e) => {
                tracing::error!(error = %e, outcome = "persist_failed", "update");
                true
            }
        }
    }

    /// Drops calls more than a week past. Returns whether anything was removed (and the file rewritten).
    pub async fn prune(&self, now: i64) -> bool {
        let pruned = self
            .commit(false, |list| {
                let before = list.len();
                list.retain(|b| b.start > now - RETAIN_SECS);
                if list.len() < before { Ok(()) } else { Err(()) }
            })
            .await;
        match pruned {
            Ok(pruned) => pruned.is_ok(),
            Err(e) => {
                tracing::error!(error = %e, outcome = "persist_failed", "prune");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, booked};
    use std::convert::Infallible;

    const TOK: &str = "0123456789abcdef0123456789abcdef";

    fn call(start: i64, email: &str, token: &str) -> Booked {
        Booked {
            start,
            email: email.into(),
            token: token.into(),
            ..booked()
        }
    }

    async fn add(t: &Taken, b: Booked, now: i64) {
        t.reserve(b, now, |_| Ok::<(), Infallible>(()))
            .await
            .unwrap()
            .unwrap();
    }

    fn knows(t: &Taken, email: &str, now: i64) -> bool {
        has_upcoming(&t.list(), email, now)
    }

    #[tokio::test]
    async fn taken_slots_persist_and_cancel_frees_them() {
        let d = TempDir::new("store");
        let path = d.file();
        let now = 1_000_000;
        let start = now + 3600;
        let t = Taken::load(path.clone()).unwrap();
        add(&t, call(start, "Ada@Example.com", TOK), now).await;
        let t = Taken::load(path.clone()).unwrap();
        assert_eq!(t.starts(), vec![start]);
        assert!(knows(&t, "ada@example.com", now) && !knows(&t, "bob@example.com", now));
        // wrong token, empty token, a guess of the right length and past calls do nothing
        for wrong in ["nope", "", "0123456789abcdef0123456789abcdee"] {
            assert!(t.cancel(wrong, now).await.unwrap().is_none());
        }
        assert!(t.by_token(TOK, start + 1).is_none());
        assert_eq!(t.by_token(TOK, now).unwrap().name, "Ada");
        assert_eq!(t.cancel(TOK, now).await.unwrap().unwrap().name, "Ada");
        assert!(Taken::load(path).unwrap().starts().is_empty());
    }

    #[tokio::test]
    async fn old_calls_are_dropped_on_the_next_booking() {
        let d = TempDir::new("old");
        let t = Taken::load(d.file()).unwrap();
        let now = 10_000_000;
        add(
            &t,
            call(now - 8 * 86_400, "a@b.co", &"a".repeat(32)),
            now - 9 * 86_400,
        )
        .await;
        add(&t, call(now + 100, "c@d.co", TOK), now).await;
        assert_eq!(t.starts(), vec![now + 100]);
    }

    #[test]
    fn a_damaged_file_is_an_error_not_an_empty_list() {
        let d = TempDir::new("bad");
        let path = d.file();
        std::fs::write(&path, b"{not json").unwrap();
        let err = Taken::load(path.clone()).err().unwrap();
        assert!(
            err.contains("bookings.json") && err.contains("not a bookings file"),
            "{err}"
        );
        std::fs::write(&path, b"  \n").unwrap();
        assert!(Taken::load(path).is_ok());
        assert!(Taken::load(d.path().join("missing.json")).is_ok());
    }

    #[tokio::test]
    async fn the_file_holds_only_what_it_needs() {
        let d = TempDir::new("shape");
        let t = Taken::load(d.file()).unwrap();
        let b = call(2_000_000, "a@b.co", TOK);
        let id = derive_id(&b);
        add(&t, b, 1_000_000).await;
        assert_eq!(
            std::fs::read_to_string(d.file()).unwrap(),
            format!(
                r#"[{{"start":2000000,"email":"a@b.co","name":"Ada","token":"{TOK}","id":"{id}","updated_at":1000000}}]"#
            )
        );
    }

    #[tokio::test]
    async fn a_cancelled_call_leaves_a_marker_with_nothing_of_the_visitor() {
        let d = TempDir::new("marker");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        let b = Booked {
            reference: Some("r-1".into()),
            phone: "5550100199".into(),
            note: "PRIVATE-NOTE".into(),
            ..call(now + 3600, "ada@example.com", TOK)
        };
        add(&t, b, now).await;
        let (listed, more) = t.changed_since(0, 10);
        assert!(!more && listed.len() == 1);
        let (id, booked_at) = (listed[0].id.clone(), listed[0].updated_at);
        assert_eq!((id.len(), booked_at), (32, now));
        assert_ne!(id, TOK, "the id is not the cancel token");

        // cancelled in the very second it was booked: the stamp still moves, so a poller sees it
        let was = t.cancel(TOK, now).await.unwrap().unwrap();
        assert_eq!(
            (was.email.as_str(), was.name.as_str()),
            ("ada@example.com", "Ada")
        );
        let saved = std::fs::read_to_string(d.file()).unwrap();
        for private in ["ada@example.com", "Ada", TOK, "PRIVATE-NOTE", "5550100199"] {
            assert!(!saved.contains(private), "{private} is still in {saved}");
        }
        let (after, _) = t.changed_since(booked_at, 10);
        assert_eq!(after.len(), 1);
        let gone = &after[0];
        assert!(gone.canceled && gone.id == id && gone.updated_at > booked_at);
        assert_eq!(
            (gone.reference.as_deref(), gone.start),
            (Some("r-1"), now + 3600)
        );

        // the time is free, the cancel link is dead, and nothing is owed a reminder
        assert!(t.starts().is_empty() && t.by_token(TOK, now).is_none());
        assert!(!knows(&t, "ada@example.com", now) && t.upcoming(now) == 0);
        assert!(t.due_reminders(now, 24 * 365).is_empty() && t.unfinished(now).is_empty());
        assert!(
            t.cancel(TOK, now).await.unwrap().is_none(),
            "cancelling twice finds nothing"
        );
        // the marker is on disk too
        let again = Taken::load(d.file()).unwrap();
        assert!(again.changed_since(0, 10).0[0].canceled);
    }

    #[tokio::test]
    async fn a_call_nobody_was_told_about_is_taken_back_without_a_trace() {
        let d = TempDir::new("release");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        let held = Booked {
            pending: true,
            ..call(now + 3600, "a@b.co", TOK)
        };
        add(&t, held, now).await;
        assert!(
            t.changed_since(0, 10).0.is_empty(),
            "not listed while unfinished"
        );
        t.release(TOK).await.unwrap();
        assert_eq!(std::fs::read_to_string(d.file()).unwrap(), "[]");
        assert!(t.starts().is_empty());
    }

    fn changed(id: &str, updated_at: i64) -> Booked {
        Booked {
            id: id.into(),
            updated_at,
            ..booked()
        }
    }

    fn ids(list: &[Booked]) -> Vec<&str> {
        list.iter().map(|b| b.id.as_str()).collect()
    }

    #[test]
    fn changes_come_oldest_first_after_the_asked_for_time() {
        let list = [
            changed("d", 30),
            changed("a", 10),
            changed("c", 20),
            Booked {
                pending: true,
                ..changed("held", 25)
            },
            changed("b", 20),
        ];
        let (got, more) = changed_since(&list, 0, 10);
        assert!(!more);
        // by when it changed; the two at 20 keep the order they have on record
        assert_eq!(ids(&got), ["a", "c", "b", "d"]);
        // `since` is exclusive
        assert_eq!(ids(&changed_since(&list, 20, 10).0), ["d"]);
        assert!(changed_since(&list, 30, 10).0.is_empty());
        // a call from before changes were stamped (0) is not listed
        assert!(changed_since(&[changed("old", 0)], 0, 10).0.is_empty());
    }

    #[test]
    fn a_long_answer_is_cut_and_asking_again_from_its_last_stamp_continues_it() {
        let list: Vec<Booked> = [("a", 10), ("b", 20), ("c", 30), ("d", 40), ("e", 50)]
            .iter()
            .map(|(id, at)| changed(id, *at))
            .collect();
        let (got, more) = changed_since(&list, 0, 2);
        assert_eq!((ids(&got), more), (vec!["a", "b"], true));
        let (got, more) = changed_since(&list, 20, 2);
        assert_eq!((ids(&got), more), (vec!["c", "d"], true));
        let (got, more) = changed_since(&list, 40, 2);
        assert_eq!((ids(&got), more), (vec!["e"], false));
        // exactly as many as fit is not "more"
        assert!(!changed_since(&list, 0, 5).1);
        // the real page size: 501 waiting, 500 given, one more to ask for
        let many: Vec<Booked> = (0..=API_PAGE as i64)
            .map(|i| changed(&i.to_string(), 100 + i))
            .collect();
        let (got, more) = changed_since(&many, 0, API_PAGE);
        assert_eq!((got.len(), more), (API_PAGE, true));
        let last = got.last().unwrap().updated_at;
        assert_eq!(changed_since(&many, last, API_PAGE).0.len(), 1);
        assert!(!changed_since(&many[1..], 0, API_PAGE).1);
    }

    #[tokio::test]
    async fn every_change_gets_a_stamp_of_its_own_even_within_one_second() {
        let d = TempDir::new("stamps");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        let (a, b) = ("1".repeat(32), "2".repeat(32));
        // both are held in the same second; the second to be finished is stamped after the first
        let held = |token: &str, start| Booked {
            pending: true,
            ..call(start, &format!("{token}@b.co"), token)
        };
        add(&t, held(&a, now + 3600), now).await;
        add(&t, held(&b, now + 7200), now).await;
        assert!(t.changed_since(0, 10).0.is_empty());
        assert!(t.finish(&b, now).await);
        let seen = t.changed_since(0, 10).0;
        assert_eq!(seen.len(), 1);
        // the client has moved its `since` on; finishing the other must still show up
        assert!(t.finish(&a, now).await);
        let (later, _) = t.changed_since(seen[0].updated_at, 10);
        assert_eq!(later.len(), 1);
        assert!(later[0].updated_at > seen[0].updated_at);
        t.cancel(&a, now).await.unwrap().unwrap();
        let (cancelled, _) = t.changed_since(later[0].updated_at, 10);
        assert_eq!((cancelled.len(), cancelled[0].canceled), (1, true));
        assert!(
            !t.finish(&a, now).await,
            "a cancelled call cannot be finished"
        );
    }

    #[test]
    fn calls_written_before_ids_were_kept_get_one_that_stays_the_same() {
        let d = TempDir::new("legacy");
        std::fs::write(
            d.file(),
            format!(r#"[{{"start":2000000,"email":"a@b.co","name":"Ada","token":"{TOK}"}}]"#),
        )
        .unwrap();
        let (first, second) = (
            Taken::load(d.file()).unwrap(),
            Taken::load(d.file()).unwrap(),
        );
        let (a, b) = (
            first.changed_since(-1, 10).0,
            second.changed_since(-1, 10).0,
        );
        assert_eq!(a[0].id.len(), 32);
        assert_eq!(a[0].id, b[0].id);
        assert!(
            first.changed_since(0, 10).0.is_empty(),
            "it was never stamped"
        );
        assert!(first.by_token(TOK, 0).is_some());
    }

    #[tokio::test]
    async fn a_refused_booking_changes_nothing() {
        let d = TempDir::new("refused");
        let t = Taken::load(d.file()).unwrap();
        let refused = t
            .reserve(call(2_000_000, "a@b.co", TOK), 1_000_000, |_| Err("no"))
            .await
            .unwrap();
        assert_eq!(refused, Err("no"));
        assert!(t.starts().is_empty() && !d.file().exists());
    }

    #[tokio::test]
    async fn a_write_that_fails_books_and_cancels_nothing() {
        let d = TempDir::new("disk");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        add(&t, call(now + 3600, "a@b.co", TOK), now).await;
        // a folder where the temporary file goes: every write now fails
        let in_the_way = d.file().with_extension("json.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        let other = "b".repeat(32);
        assert!(
            t.reserve(call(now + 7200, "c@d.co", &other), now, |_| Ok::<
                (),
                Infallible,
            >(
                ()
            ))
            .await
            .is_err()
        );
        assert_eq!(
            t.starts(),
            vec![now + 3600],
            "the failed booking is not held"
        );
        assert!(t.cancel(TOK, now).await.is_err());
        assert!(t.by_token(TOK, now).is_some(), "the call is still booked");
        // a note on a booking is kept in memory even so
        assert!(t.update(TOK, |b| b.reminded = true).await);
        assert!(t.by_token(TOK, now).unwrap().reminded);
        // and once the disk works again everything is written
        std::fs::remove_dir(&in_the_way).unwrap();
        add(&t, call(now + 7200, "c@d.co", &other), now).await;
        let again = Taken::load(d.file()).unwrap();
        assert_eq!(again.starts().len(), 2);
        assert!(again.by_token(TOK, now).unwrap().reminded);
    }

    #[tokio::test]
    async fn a_change_is_finished_even_if_nobody_waits_for_it() {
        let d = TempDir::new("dropped");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        for i in 0..20 {
            let token = format!("{i:032x}");
            let change = t.reserve(call(now + 3600 + i, "a@b.co", &token), now, |_| {
                Ok::<(), Infallible>(())
            });
            // polled once, then dropped
            let _ = tokio::time::timeout(std::time::Duration::ZERO, change).await;
        }
        // the next change waits its turn behind whatever is still being written
        add(&t, call(now + 9999, "z@b.co", TOK), now).await;
        let on_disk = Taken::load(d.file()).unwrap().starts();
        assert_eq!(on_disk, t.starts(), "the file and the list agree");
    }

    #[test]
    fn a_second_server_cannot_open_the_same_file() {
        let d = TempDir::new("lock");
        let first = Taken::open(d.file()).unwrap();
        let err = Taken::open(d.file()).err().unwrap();
        assert!(err.contains("in use by another openslot"), "{err}");
        // reading it (as `openslot check` does) is still fine
        assert!(Taken::load(d.file()).is_ok());
        drop(first);
        assert!(Taken::open(d.file()).is_ok());
    }

    #[tokio::test]
    async fn reminders_are_picked_once_inside_the_window() {
        let d = TempDir::new("remind");
        let now = 5_000_000;
        let t = Taken::load(d.file()).unwrap();
        let (t1, t2, t3) = ("1".repeat(32), "2".repeat(32), "3".repeat(32));
        add(&t, call(now + 2 * 3600, "a@b.co", &t1), now).await; // inside 24 h
        add(&t, call(now + 30 * 3600, "b@b.co", &t2), now).await; // outside
        let sent = Booked {
            reminded: true,
            ..call(now + 3600, "c@b.co", &t3)
        };
        add(&t, sent, now).await; // already sent
        add(&t, call(now - 60, "d@b.co", &"4".repeat(32)), now - 3600).await; // already started
        let due = t.due_reminders(now, 24);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].email, "a@b.co");
        assert!(t.due_reminders(now, 0).is_empty());
        // later, the second call comes into the window and the first has started
        let later = t.due_reminders(now + 7 * 3600, 24);
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].email, "b@b.co");
        // marking is stored: a restart does not send it again
        assert!(t.update(&t1, |b| b.reminded = true).await);
        let t = Taken::load(d.file()).unwrap();
        assert!(t.due_reminders(now, 24).is_empty());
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

    #[tokio::test]
    async fn one_inbox_is_one_person() {
        assert_eq!(canonical_email("Victim+1@Gmail.com"), "victim@gmail.com");
        assert_eq!(
            canonical_email("v.i.c.t.i.m@googlemail.com"),
            "victim@gmail.com"
        );
        assert_eq!(
            canonical_email("\"victim\"+x@gmail.com"),
            "victim@gmail.com"
        );
        // other providers: dots matter, tags do not
        assert_eq!(canonical_email("a.b+c@example.org"), "a.b@example.org");
        assert_ne!(
            canonical_email("a.b@example.org"),
            canonical_email("ab@example.org")
        );
        // gmail look-alikes are not gmail
        assert_ne!(
            canonical_email("a.b@gmail.com.example"),
            canonical_email("ab@gmail.com.example")
        );

        let d = TempDir::new("canon");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        add(&t, call(now + 3600, "victim+1@gmail.com", TOK), now).await;
        for same in [
            "v.ictim@gmail.com",
            "VICTIM@googlemail.com",
            "victim+spam@gmail.com",
            "vic.tim+9@googlemail.com",
        ] {
            assert!(knows(&t, same, now), "{same}");
        }
        assert!(!knows(&t, "victim2@gmail.com", now) && !knows(&t, "victim@example.com", now));
        // a finished call does not block
        assert!(!knows(&t, "victim@gmail.com", now + 7200));
    }

    #[tokio::test]
    async fn the_background_prune_removes_old_calls_and_saves() {
        let d = TempDir::new("prune");
        let t = Taken::load(d.file()).unwrap();
        let now = 50_000_000;
        // both go in while they are still fresh, so booking itself prunes nothing
        let old = call(now - 8 * 86_400, "a@b.co", &"a".repeat(32));
        let recent = call(now - 86_400, "a@b.co", &"b".repeat(32));
        add(&t, old, now - 9 * 86_400).await;
        add(&t, recent, now - 9 * 86_400).await;
        assert_eq!(t.starts().len(), 2);
        assert!(t.prune(now).await);
        assert_eq!(t.starts(), vec![now - 86_400]);
        assert_eq!(
            Taken::load(d.file()).unwrap().starts().len(),
            1,
            "the file was rewritten"
        );
        assert!(!t.prune(now).await, "nothing more to remove, no rewrite");
    }

    #[tokio::test]
    async fn a_booking_that_is_gone_cannot_be_changed() {
        let d = TempDir::new("gone");
        let t = Taken::load(d.file()).unwrap();
        let now = 1_000_000;
        add(&t, call(now + 3600, "a@b.co", TOK), now).await;
        assert!(t.cancel(TOK, now).await.unwrap().is_some());
        assert!(!t.update(TOK, |b| b.reminded = true).await);
    }
}
