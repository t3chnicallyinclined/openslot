//! Telling people: what follows a booking or a cancellation (the calendar event and the emails), the
//! reminders, and the once-a-minute chores.
//!
//! Never logged: names, emails, phone numbers, notes, cancel tokens, SMTP, Google or calendar credentials.

use std::time::Duration;

use chrono::Utc;
use lettre::message::MultiPart;

use crate::booking::{self, Booking};
use crate::caldav;
use crate::gcal;
use crate::mail::{self, Mailer};
use crate::slack;
use crate::store::Booked;
use crate::web::{App, Shared};

/// The invitation or plain text for one booking mail. When Google holds the event it has already sent its
/// own invite, so ours is plain and nobody gets two. The owner's is plain too when the call is already on
/// their own calendar.
fn booking_parts(
    app: &App,
    m: &Mailer,
    b: &Booking,
    uid: &str,
    text: String,
    for_owner: bool,
) -> MultiPart {
    if b.invited || (for_owner && b.on_calendar) {
        return mail::plain(text);
    }
    let ics = if for_owner {
        b.ics(&app.cfg, uid, &m.sender(), &m.owner(), true)
    } else {
        b.ics(&app.cfg, uid, &m.owner(), &b.email, false)
    };
    mail::invitation(text, ics, "REQUEST")
}

/// Finishes a booking whose slot is already held under `token`: the calendar event, then the owner's
/// email, then the visitor's. `b` comes back saying what happened (invited by Google, the video link).
///
/// `Err` means the owner could not be told by any route; the slot has been given back.
pub async fn confirm(app: &App, b: &mut Booking, token: &str, uid: &str) -> Result<(), ()> {
    let cfg = &app.cfg;
    let cancel_url = cfg.cancel_url(token);

    // Google first, so both emails can say what happened. If it fails the booking still goes ahead on
    // the emailed invite (and the standing link, if one is set).
    let mut event = String::new();
    let host = cfg.host_for(b.host.as_deref());
    if let Some(google) = &app.google {
        let new = gcal::NewEvent {
            start: b.start,
            minutes: cfg.minutes,
            attendee: &b.email,
            host_email: host.and_then(|h| h.email.as_deref()),
            summary: &booking::summary(cfg, b.host.as_deref()),
            description: &b.event_description(cfg, &cancel_url),
            location: if b.phone_call { "Phone call" } else { "" },
            tz: cfg.tz.name(),
            meet: !b.phone_call,
            request_id: token,
        };
        match google.create(&new).await {
            Ok(made) => {
                event = made.id;
                b.invited = true;
                if !b.phone_call {
                    b.meet = made.meet; // a fresh link, or none: never the standing one on a Google invite
                    b.host_meet.clear();
                }
                let (id, link, phone) = (event.clone(), b.meet.clone(), b.phone_call);
                app.store
                    .update(token, |r| {
                        r.event = id;
                        r.uid.clear();
                        if !phone {
                            r.meet = link;
                        }
                    })
                    .await;
            }
            Err(e) => tracing::error!(error = %e, outcome = "google_failed", "book"),
        }
    } else if let Some(calendar) = &app.caldav {
        // The owner's own calendar. If it fails the owner gets the emailed invite instead.
        let name = caldav::resource_name(uid);
        match calendar
            .put(&name, b.calendar_entry(cfg, uid, &cancel_url))
            .await
        {
            Ok(()) => {
                b.on_calendar = true;
                event = name.clone();
                app.store.update(token, |r| r.event = name).await;
            }
            Err(e) => tracing::error!(error = %e, outcome = "caldav_failed", "book"),
        }
    }
    let b = &*b;

    match &app.mailer {
        Some(m) => {
            let told = m
                .tell_owner(
                    Some((&b.name, &b.email)),
                    b.owner_subject(cfg),
                    booking_parts(app, m, b, uid, b.owner_body(cfg, &cancel_url), true),
                )
                .await;
            if let Err(class) = told {
                tracing::error!(error = %class, outcome = "smtp_failed", "book");
                // With the event on the owner's calendar, the call is booked anyway.
                if !b.invited && !b.on_calendar {
                    undo(app, token, &event).await;
                    return Err(());
                }
            }
            // The visitor's copy carries only fixed text and the time, so the form can't be used to
            // mail arbitrary words to a stranger.
            let told = m
                .tell_visitor(
                    &b.email,
                    b.visitor_subject(cfg),
                    booking_parts(app, m, b, uid, b.visitor_body(cfg, &cancel_url), false),
                )
                .await;
            match told {
                Ok(()) => tracing::info!(outcome = "booked", "book"),
                Err(class) => {
                    tracing::warn!(error = %class, outcome = "booked_no_confirmation", "book");
                }
            }
        }
        None if app.google.is_none() && app.caldav.is_none() => tracing::warn!(
            outcome = "booked_no_email",
            "booking saved, but no email is configured so nobody was told"
        ),
        None => tracing::info!(outcome = "booked_no_email", "book"),
    }
    // finished: from now on the booking is there for anyone who asks the bookings API
    app.store.finish(token, Utc::now().timestamp()).await;
    tell_slack(
        app,
        slack::booked(
            cfg,
            &slack::Notice {
                name: &b.name,
                email: &b.email,
                start: b.start,
                phone_call: b.phone_call,
                meet: &b.meet,
                reference: b.reference.as_deref(),
                host: host.map(|h| h.name.as_str()),
            },
        ),
    );
    Ok(())
}

/// Posts a notice to Slack, if it is on, on a task of its own: the visitor is not kept waiting for it,
/// and a stop still lets it finish.
fn tell_slack(app: &App, text: String) {
    if let Some(slack) = app.slack.clone() {
        app.jobs.spawn(async move {
            slack.send(&text).await;
        });
    }
}

/// Gives the slot back (and removes any calendar event) when a booking cannot be completed. Nobody was
/// told about it, so it leaves no trace.
async fn undo(app: &App, token: &str, event: &str) {
    if let Err(e) = app.store.release(token).await {
        tracing::error!(error = %e, outcome = "persist_failed", "book");
    }
    if let (Some(g), false) = (&app.google, event.is_empty())
        && let Err(e) = g.delete(event).await
    {
        tracing::error!(error = %e, outcome = "google_failed", "book");
    }
    if let (Some(c), false) = (&app.caldav, event.is_empty())
        && let Err(e) = c.delete(event).await
    {
        tracing::error!(error = %e, outcome = "caldav_failed", "book");
    }
}

/// After a call has been taken off the list: removes the calendar event and tells both sides.
pub async fn cancelled(app: &App, b: &Booked) {
    let cfg = &app.cfg;
    tell_slack(
        app,
        slack::cancelled(
            cfg,
            &slack::Notice {
                name: &b.name,
                email: &b.email,
                start: b.at(),
                phone_call: b.phone_call,
                meet: &b.meet,
                reference: b.reference.as_deref(),
                host: cfg.host_for(b.host.as_deref()).map(|h| h.name.as_str()),
            },
        ),
    );
    if let (Some(google), false) = (&app.google, b.event.is_empty())
        && let Err(e) = google.delete(&b.event).await
    {
        tracing::error!(error = %e, outcome = "google_failed", "cancel");
    }
    // The owner's own calendar entry is removed here; they were never sent an invitation to withdraw.
    let on_calendar = app.caldav.is_some() && !b.event.is_empty();
    if let (Some(calendar), true) = (&app.caldav, on_calendar)
        && let Err(e) = calendar.delete(&b.event).await
    {
        tracing::error!(error = %e, outcome = "caldav_failed", "cancel");
    }
    let Some(m) = &app.mailer else {
        return;
    };
    // With an emailed invitation out there, the cancellation withdraws it from both calendars.
    let withdraw = |text: String, organizer: &str, attendee: &str, emailed: bool| {
        if b.uid.is_empty() || !emailed {
            mail::plain(text)
        } else {
            let ics = booking::withdrawal(cfg, b, organizer, attendee);
            mail::invitation(text, ics, "CANCEL")
        }
    };
    let (sender, owner) = (m.sender(), m.owner());
    let told = m
        .tell_owner(
            Some(("", &b.email)),
            booking::cancel_owner_subject(cfg, b),
            withdraw(
                booking::cancel_owner_body(cfg, b),
                &sender,
                &owner,
                !on_calendar,
            ),
        )
        .await;
    if let Err(e) = told {
        tracing::warn!(error = %e, outcome = "owner_not_told", "cancel");
    }
    let told = m
        .tell_visitor(
            &b.email,
            booking::cancel_visitor_subject(cfg, b),
            withdraw(booking::cancel_visitor_body(cfg, b), &owner, &b.email, true),
        )
        .await;
    if let Err(e) = told {
        tracing::warn!(error = %e, outcome = "visitor_not_told", "cancel");
    }
}

/// One reminder per booking, `REMINDER_HOURS` before the call. The flag is saved before sending, so a
/// restart (or a failed send) never produces a second one.
async fn send_due_reminders(app: &App) {
    let (Some(m), cfg) = (&app.mailer, &app.cfg) else {
        return;
    };
    let due = app
        .store
        .due_reminders(Utc::now().timestamp(), cfg.reminder_hours);
    for b in due {
        // cancelled since the list was made: nothing to remind
        if !app.store.update(&b.token, |r| r.reminded = true).await {
            continue;
        }
        let body = booking::reminder_body(cfg, &b, &cfg.cancel_url(&b.token));
        let told = m
            .tell_visitor(
                &b.email,
                booking::reminder_subject(cfg, &b),
                mail::plain(body),
            )
            .await;
        match told {
            Ok(()) => tracing::info!(outcome = "sent", "reminder"),
            Err(e) => tracing::warn!(error = %e, outcome = "not_sent", "reminder"),
        }
    }
}

/// What `spawn_background` does first. A call whose booking was cut short (the server was killed between holding the slot and
/// sending the emails) is not left for nobody to notice. The owner is told to check with the visitor.
#[cfg(test)]
pub async fn recover(app: &App) {
    tell_unfinished(app, app.store.unfinished(Utc::now().timestamp())).await;
}

async fn tell_unfinished(app: &App, unfinished: Vec<Booked>) {
    let cfg = &app.cfg;
    for b in unfinished {
        tracing::warn!(outcome = "unfinished", "book");
        if let Some(m) = &app.mailer {
            let body = booking::unfinished_body(cfg, &b, &cfg.cancel_url(&b.token));
            let told = m
                .tell_owner(
                    Some((&b.name, &b.email)),
                    booking::unfinished_subject(cfg, &b),
                    mail::plain(body),
                )
                .await;
            if let Err(e) = told {
                // left marked, so the next start tries again
                tracing::error!(error = %e, outcome = "owner_not_told", "book");
                continue;
            }
        }
        app.store.finish(&b.token, Utc::now().timestamp()).await;
    }
}

/// The once-a-minute chores: forget calls more than a week past (and rewrite the file), send reminders.
pub async fn background_tick(app: &App) {
    app.store.prune(Utc::now().timestamp()).await;
    send_due_reminders(app).await;
}

/// Runs the chores for as long as the server does.
pub fn spawn_background(app: &Shared) {
    let app = app.clone();
    // Listed now, before the first request can be served, so a booking made right after the start is
    // not mistaken for one that was cut short.
    let unfinished = app.store.unfinished(Utc::now().timestamp());
    tokio::spawn(async move {
        tell_unfinished(&app, unfinished).await;
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        // after a stall, carry on at the usual pace instead of catching up in a burst
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut n = 0u32;
        loop {
            tick.tick().await;
            background_tick(&app).await;
            n += 1;
            if n.is_multiple_of(10) {
                app.prune_limiters();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Limits;
    use crate::testutil::{FakeSmtp, TempDir, app, booked, open_starts, sample_hosts, send};
    use crate::web::router;
    use axum::http::StatusCode;
    use serde_json::json;
    use std::convert::Infallible;

    const QUICK: Duration = Duration::from_millis(0);

    /// One header line of a message.
    fn header<'a>(mail: &'a str, name: &str) -> &'a str {
        mail.lines()
            .find(|l| l.starts_with(name) && l[name.len()..].starts_with(':'))
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_booking_and_its_cancellation_mail_both_sides() {
        let dir = TempDir::new("mail");
        let smtp = FakeSmtp::start(QUICK).await;
        let app = app(
            &dir,
            &[
                ("BUSINESS_NAME", "Acme"),
                ("PUBLIC_URL", "https://book.example.com"),
            ],
            Some(smtp.port),
            Limits::default(),
        );
        let router = router(app.clone());
        let start = open_starts(&router).await[0].clone();
        let (st, _, r) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.5",
            &[],
            json!({"start": start, "name": "Zed Quux", "email": "zed@example.com", "mode": "phone",
                   "phone": "555 0100 4242", "note": "NOTE-MARKER"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(r["email"], json!(true));
        let mail = smtp.messages();
        assert_eq!(mail.len(), 2);
        // the owner first, with what was typed and a reply address; then the visitor, without it
        let (owner, visitor) = (&mail[0], &mail[1]);
        assert!(owner.contains("To: owner@example.com") && owner.contains("NOTE-MARKER"));
        let reply_to = header(owner, "Reply-To");
        assert!(
            reply_to.contains("Zed Quux") && reply_to.contains("<zed@example.com>"),
            "{reply_to}"
        );
        assert!(owner.contains("METHOD:REQUEST") && owner.contains("invite.ics"));
        assert!(visitor.contains("To: zed@example.com"));
        let (from, reply_to) = (header(visitor, "From"), header(visitor, "Reply-To"));
        assert!(
            from.contains("Acme") && from.contains("<booking@example.com>"),
            "{from}"
        );
        assert!(reply_to.contains("<owner@example.com>"), "{reply_to}");
        assert!(!visitor.contains("NOTE-MARKER") && !visitor.contains("Quux"));
        assert!(!visitor.contains("4242"));
        // the server introduces itself by the site's name
        assert!(smtp.hellos().iter().all(|h| h == "EHLO book.example.com"));
        // nothing is left marked unfinished, and nothing typed stays in the file once it was mailed
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert!(
            !saved.contains("pending") && !saved.contains("NOTE-MARKER"),
            "{saved}"
        );

        // cancelling withdraws the invitation from both calendars
        let token = serde_json::from_str::<serde_json::Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st, ..) = send(
            &router,
            "POST",
            "/api/cancel",
            "203.0.113.5",
            &[],
            json!({"token": token, "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let mail = smtp.messages();
        assert_eq!(mail.len(), 4);
        assert!(mail[2].contains("To: owner@example.com") && mail[2].contains("METHOD:CANCEL"));
        assert!(mail[3].contains("To: zed@example.com") && mail[3].contains("METHOD:CANCEL"));
        assert!(!mail[3].contains("Quux"));
    }

    #[tokio::test]
    async fn with_signed_passes_each_call_has_its_own_room_and_each_side_its_own_link() {
        use crate::meet::tests::claims;
        const KEY: &str = "an-example-signing-key";

        /// Every video link in a message, with mail line wrapping and folded invite lines undone.
        fn links(mail: &str) -> Vec<String> {
            let text = mail
                .replace("\r\n", "\n")
                .replace("=\n", "")
                .replace("=3D", "=")
                .replace("\n ", "");
            let mut found: Vec<String> = text
                .split("https://meet.example.com/")
                .skip(1)
                .map(|rest| {
                    let end = rest
                        .find(|c: char| c.is_whitespace() || c == '\\')
                        .unwrap_or(rest.len());
                    format!("https://meet.example.com/{}", &rest[..end])
                })
                .collect();
            found.sort();
            found.dedup();
            found
        }

        let dir = TempDir::new("passes");
        let smtp = FakeSmtp::start(QUICK).await;
        let app = app(
            &dir,
            &[
                ("BUSINESS_NAME", "Acme"),
                ("MEET_URL", "https://meet.example.com/{room}"),
                ("MEET_JWT_SECRET", KEY),
                ("MEET_JWT_ISSUER", "acme"),
            ],
            Some(smtp.port),
            Limits::default(),
        );
        let router = router(app.clone());
        let starts = open_starts(&router).await;
        let mut rooms = Vec::new();
        for (n, start) in starts.iter().take(2).enumerate() {
            let (st, _, r) = send(
                &router,
                "POST",
                "/api/book",
                "203.0.113.5",
                &[],
                json!({"start": start, "name": "Zed Quux", "email": format!("zed{n}@example.com"),
                       "mode": "video"}),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{r}");
            assert_eq!(r["how"], json!("Your invite has the video link."));
            assert!(
                !r.to_string().contains("jwt"),
                "the page never shows a link"
            );

            let mail = smtp.messages();
            let (owner, visitor) = (&mail[2 * n], &mail[2 * n + 1]);
            assert!(owner.contains("To: owner@example.com"));
            assert!(visitor.contains(&format!("To: zed{n}@example.com")));
            // the visitor is sent one link, a plain participant's
            let theirs = links(visitor);
            assert_eq!(theirs.len(), 1, "{theirs:?}");
            let guest = claims(&theirs[0], KEY);
            assert_eq!(guest["context"]["user"], json!({"moderator": false}));
            // the owner's invite carries the host's link to the same room, and no other
            let ours = links(owner);
            assert_eq!(ours.len(), 1, "{ours:?}");
            assert_ne!(ours[0], theirs[0]);
            let host = claims(&ours[0], KEY);
            assert_eq!(
                host["context"]["user"],
                json!({"moderator": true, "name": "Acme"})
            );
            assert_eq!(host["room"], guest["room"]);
            // in the invite, not in the words of the email: a reply to it goes to the visitor
            assert!(
                owner
                    .replace("\r\n", "\n")
                    .replace("=\n", "")
                    .contains("Your host link is on the attached invite")
            );
            let words = owner.split("BEGIN:VCALENDAR").next().unwrap();
            assert!(links(words).is_empty(), "{words}");
            // the pass ends two hours after the call does
            let ends = chrono::DateTime::parse_from_rfc3339(start)
                .unwrap()
                .timestamp()
                + 30 * 60;
            assert_eq!(guest["exp"], json!(ends + 7200));
            rooms.push(guest["room"].as_str().unwrap().to_owned());
            // the file keeps the visitor's link, for their reminder; never the host's
            let saved = std::fs::read_to_string(dir.file()).unwrap();
            assert!(saved.contains(&theirs[0]) && !saved.contains(&ours[0]));
        }
        assert_ne!(rooms[0], rooms[1]);
    }

    #[tokio::test]
    async fn with_a_caldav_calendar_the_call_goes_on_it_and_busy_times_are_hidden() {
        use crate::caldav::tests::{Fake, serve};
        use std::sync::Arc;

        // the times a server with no calendar would offer: the first stays free, the second is busy
        let plain = TempDir::new("caldav-plain");
        let all = open_starts(&router(app(&plain, &[], None, Limits::default()))).await;
        let (free, held) = (all[0].clone(), all[1].clone());
        let held_stamp = chrono::DateTime::parse_from_rfc3339(&held)
            .unwrap()
            .with_timezone(&Utc)
            .format("%Y%m%dT%H%M%SZ");
        let fake = Arc::new(Fake {
            busy_reply: Some(format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VFREEBUSY\r\nFREEBUSY:{held_stamp}/PT30M\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n"
            )),
            ..Default::default()
        });
        let url = serve(fake.clone()).await;
        let dir = TempDir::new("caldav");
        let smtp = FakeSmtp::start(QUICK).await;
        let app = app(
            &dir,
            &[
                ("CALDAV_URL", &url),
                ("CALDAV_USER", "sam"),
                ("CALDAV_PASSWORD", "example-only"),
                ("MEET_URL", "https://meet.example.com/room"),
            ],
            Some(smtp.port),
            Limits::default(),
        );
        let router = router(app.clone());
        let offered = open_starts(&router).await;
        assert!(offered.contains(&free) && !offered.contains(&held));
        let book = |start: &str| {
            json!({"start": start, "name": "Zed Quux", "email": "zed@example.com", "mode": "video",
                   "note": "NOTE-MARKER"})
        };
        // a busy time cannot be had by asking for it directly
        let (st, ..) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.5",
            &[],
            book(&held),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(fake.sent("PUT").is_empty());

        let (st, _, r) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.5",
            &[],
            book(&free),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        // one entry on the calendar: the owner's words, addressed to nobody
        let put = fake.sent("PUT");
        assert_eq!(put.len(), 1);
        let (path, entry) = (&put[0].0, put[0].1.replace("\r\n ", ""));
        assert!(
            path.starts_with("PUT /dav/cal/sam/default/") && path.ends_with(".ics"),
            "{path}"
        );
        assert!(
            entry.contains("SUMMARY:30-minute call: Zed Quux"),
            "{entry}"
        );
        assert!(
            entry.contains("zed@example.com")
                && entry.contains("NOTE-MARKER")
                && entry.contains("https://meet.example.com/room")
                && entry.contains("?cancel=")
        );
        assert!(
            !entry.contains("ATTENDEE")
                && !entry.contains("METHOD")
                && !entry.contains("ORGANIZER")
        );
        // the owner's email needs no invite (it is on the calendar); the visitor still gets theirs
        let mail = smtp.messages();
        assert_eq!(mail.len(), 2);
        assert!(
            mail[0].contains("To: owner@example.com") && mail[0].contains("It is on your calendar")
        );
        assert!(!mail[0].contains("METHOD:REQUEST") && !mail[0].contains("invite.ics"));
        assert!(mail[1].contains("To: zed@example.com") && mail[1].contains("METHOD:REQUEST"));
        assert!(!mail[1].contains("NOTE-MARKER"));

        // cancelling takes the entry off the calendar and withdraws the visitor's invitation
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        let rows = serde_json::from_str::<serde_json::Value>(&saved).unwrap();
        let name = rows[0]["event"].as_str().unwrap().to_owned();
        assert!(path.ends_with(&format!("/{name}")), "{name}");
        let token = rows[0]["token"].as_str().unwrap().to_owned();
        let (st, ..) = send(
            &router,
            "POST",
            "/api/cancel",
            "203.0.113.5",
            &[],
            json!({"token": token, "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let gone = fake.sent("DELETE");
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].0, format!("DELETE /dav/cal/sam/default/{name}"));
        let mail = smtp.messages();
        assert_eq!(mail.len(), 4);
        assert!(mail[2].contains("To: owner@example.com") && !mail[2].contains("METHOD:CANCEL"));
        assert!(mail[3].contains("To: zed@example.com") && mail[3].contains("METHOD:CANCEL"));
    }

    #[tokio::test]
    async fn if_the_caldav_calendar_refuses_the_owner_gets_the_emailed_invite() {
        use crate::caldav::tests::{Fake, serve};
        use std::sync::Arc;

        let fake = Arc::new(Fake {
            locked: true,
            ..Default::default()
        });
        let url = serve(fake.clone()).await;
        let dir = TempDir::new("caldav-down");
        let smtp = FakeSmtp::start(QUICK).await;
        let app = app(
            &dir,
            &[
                ("CALDAV_URL", &url),
                ("CALDAV_USER", "sam"),
                ("CALDAV_PASSWORD", "example-only"),
            ],
            Some(smtp.port),
            Limits::default(),
        );
        let router = router(app.clone());
        let start = open_starts(&router).await[0].clone();
        let (st, _, r) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.5",
            &[],
            json!({"start": start, "name": "A", "email": "a@example.com", "mode": "video"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        let mail = smtp.messages();
        assert_eq!(mail.len(), 2);
        assert!(mail[0].contains("METHOD:REQUEST") && mail[0].contains("The invite is attached"));
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        assert!(
            !saved.contains("\"event\"") && !saved.contains("pending"),
            "{saved}"
        );
    }

    #[tokio::test]
    async fn a_request_that_goes_away_still_gets_its_booking_finished() {
        let dir = TempDir::new("dropped");
        let smtp = FakeSmtp::start(Duration::from_millis(400)).await;
        let app = app(&dir, &[], Some(smtp.port), Limits::default());
        let router = router(app.clone());
        let start = open_starts(&router).await[0].clone();
        let request = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.6",
            &[],
            json!({"start": start, "name": "A", "email": "a@example.com", "mode": "video"}),
        );
        // the visitor closes the tab while the first email is still being sent
        assert!(
            tokio::time::timeout(Duration::from_millis(150), request)
                .await
                .is_err()
        );
        // the owner and the visitor are told all the same
        let mail = smtp.wait_for(2).await;
        assert!(mail[0].contains("To: owner@example.com"));
        assert!(mail[1].contains("To: a@example.com"));
        app.jobs.idle().await;
        assert_eq!(app.store.starts().len(), 1, "the slot is held");
        assert!(app.store.unfinished(0).is_empty());
    }

    #[tokio::test]
    async fn a_booking_nobody_could_be_told_about_is_given_back() {
        let dir = TempDir::new("nomail");
        // a port where no mail server listens
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let router = router(app(&dir, &[], Some(port), Limits::default()));
        let start = open_starts(&router).await[0].clone();
        let (st, _, r) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.7",
            &[],
            json!({"start": start, "name": "A", "email": "a@example.com", "mode": "video"}),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{r}");
        assert!(
            open_starts(&router).await.contains(&start),
            "the slot is free again"
        );
        assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), "[]");
    }

    #[tokio::test]
    async fn a_booking_cut_short_by_a_stop_is_reported_to_the_owner_at_the_next_start() {
        let dir = TempDir::new("recover");
        let smtp = FakeSmtp::start(QUICK).await;
        let app = app(&dir, &[], Some(smtp.port), Limits::default());
        let soon = Utc::now().timestamp() + 86_400;
        let held = Booked {
            start: soon,
            name: "Zed".into(),
            pending: true,
            ..booked()
        };
        let done = Booked {
            start: soon + 3600,
            token: "f".repeat(32),
            ..booked()
        };
        for b in [held, done] {
            app.store
                .reserve(b, 0, |_| Ok::<(), Infallible>(()))
                .await
                .unwrap()
                .unwrap();
        }
        recover(&app).await;
        let mail = smtp.messages();
        assert_eq!(mail.len(), 1, "only the unfinished one");
        assert!(mail[0].contains("Subject: Please check:") && mail[0].contains("Zed"));
        assert!(mail[0].contains("To: owner@example.com"));
        // once told, it is not reported again
        recover(&app).await;
        assert_eq!(smtp.messages().len(), 1);
        assert!(
            !std::fs::read_to_string(dir.file())
                .unwrap()
                .contains("pending")
        );
    }

    #[tokio::test]
    async fn a_reminder_goes_out_once() {
        let dir = TempDir::new("reminder");
        let smtp = FakeSmtp::start(QUICK).await;
        let app = app(&dir, &[], Some(smtp.port), Limits::default());
        let soon = Booked {
            start: Utc::now().timestamp() + 3600,
            ..booked()
        };
        app.store
            .reserve(soon, 0, |_| Ok::<(), Infallible>(()))
            .await
            .unwrap()
            .unwrap();
        background_tick(&app).await;
        background_tick(&app).await;
        let mail = smtp.messages();
        assert_eq!(mail.len(), 1);
        assert!(mail[0].contains("Subject: Reminder:") && mail[0].contains("To: a@b.co"));
    }

    #[tokio::test]
    async fn the_background_tick_forgets_old_calls() {
        let dir = TempDir::new("tick");
        let app = app(&dir, &[], None, Limits::default());
        let now = Utc::now().timestamp();
        let old = Booked {
            start: now - 8 * 86_400,
            ..booked()
        };
        app.store
            .reserve(old, now - 9 * 86_400, |_| Ok::<(), Infallible>(()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(app.store.starts().len(), 1);
        background_tick(&app).await;
        assert!(app.store.starts().is_empty());
        assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), "[]");
    }

    /// A server that tells a webhook on this machine about each booking and cancellation.
    fn with_slack(dir: &TempDir, url: &str, extra: &[(&str, &str)]) -> crate::web::Shared {
        let mut shared = app(dir, extra, None, Limits::default());
        let slack = crate::slack::Slack::with_pause(url, Duration::from_millis(1)).unwrap();
        std::sync::Arc::get_mut(&mut shared).unwrap().slack = Some(slack);
        shared
    }

    #[tokio::test]
    async fn slack_is_told_of_a_booking_and_of_its_cancellation() {
        let (url, seen) = crate::slack::tests::serve(vec![200]).await;
        let dir = TempDir::new("slack");
        let shared = with_slack(
            &dir,
            &url,
            &[
                ("HOST_NAME", "Sam"),
                ("MEET_URL", "https://meet.example.com/standing?a=1&b=2"),
            ],
        );
        let router = router(shared.clone());
        let start = open_starts(&router).await[0].clone();
        let (st, _, r) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.8",
            &[],
            json!({"start": start, "name": "Ada <b>& Co", "email": "ada@example.com",
                   "mode": "video", "zone": "UTC", "ref": "campaign:42", "note": "NOTE-MARKER"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        shared.jobs.idle().await;
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "{seen:?}");
            let text = serde_json::from_str::<serde_json::Value>(&seen[0]).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                text.starts_with("New booking: 30-minute call with Sam\n"),
                "{text}"
            );
            for line in [
                "Name: Ada &lt;b&gt;&amp; Co",
                "Email: ada@example.com",
                "Call: Video call",
                "Video: https://meet.example.com/standing?a=1&amp;b=2",
                "Ref: campaign:42",
            ] {
                assert!(text.contains(line), "{line} is not in {text}");
            }
            // the time is the host's (London), not the visitor's
            assert!(
                text.contains("When: ") && (text.contains("GMT") || text.contains("BST")),
                "{text}"
            );
            assert!(
                !text.contains("NOTE-MARKER"),
                "the note is not sent to Slack"
            );
        }
        // the visitor's answer says nothing of Slack or of the reference
        assert!(!r.to_string().contains("campaign") && !r.to_string().contains("slack"));

        // cancelling tells it again, with the same reference
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        let token = serde_json::from_str::<serde_json::Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st, ..) = send(
            &router,
            "POST",
            "/api/cancel",
            "203.0.113.8",
            &[],
            json!({"token": token, "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        shared.jobs.idle().await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        let text = serde_json::from_str::<serde_json::Value>(&seen[1]).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            text.starts_with("Cancelled: 30-minute call with Sam\n"),
            "{text}"
        );
        assert!(
            text.contains("Email: ada@example.com") && text.contains("Ref: campaign:42"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_slack_that_refuses_costs_the_booking_nothing() {
        // every answer is a failure: two tries for the booking, and the booking is made all the same
        let (url, seen) = crate::slack::tests::serve(vec![500]).await;
        let dir = TempDir::new("slack-down");
        let shared = with_slack(&dir, &url, &[]);
        let router = router(shared.clone());
        let start = open_starts(&router).await[0].clone();
        let (st, _, r) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.9",
            &[],
            json!({"start": start, "name": "A", "email": "a@example.com", "mode": "video"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        shared.jobs.idle().await;
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(
            !open_starts(&router).await.contains(&start),
            "the slot is held"
        );
    }

    #[tokio::test]
    async fn slack_names_the_host_of_a_booking_and_of_its_cancellation() {
        let (url, seen) = crate::slack::tests::serve(vec![200]).await;
        let dir = TempDir::new("slack-host");
        let s = sample_hosts(&dir);
        let shared = with_slack(
            &dir,
            &url,
            &[
                ("HOST_NAME", "Sam"),
                ("HOSTS_FILE", s.hosts.as_str()),
                ("PHOTOS_DIR", s.photos.as_str()),
            ],
        );
        let router = router(shared.clone());
        let all = open_starts(&router).await;
        for (i, host) in [Some("alex"), None, Some("nobody")].into_iter().enumerate() {
            let mut body = json!({"start": all[i], "name": "Ada", "email": format!("ada{i}@example.com"),
                                  "mode": "phone", "phone": "5550100199", "zone": "UTC"});
            if let Some(h) = host {
                body["host"] = json!(h);
            }
            let from = format!("203.0.113.{}", 160 + i);
            let (st, _, r) = send(&router, "POST", "/api/book", &from, &[], body).await;
            assert_eq!(st, StatusCode::OK, "{r}");
        }
        shared.jobs.idle().await;
        let texts = |seen: &std::sync::Mutex<Vec<String>>| -> Vec<String> {
            seen.lock()
                .unwrap()
                .iter()
                .map(|b| {
                    serde_json::from_str::<serde_json::Value>(b).unwrap()["text"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect()
        };
        let sent = texts(&seen);
        assert_eq!(sent.len(), 3);
        // the notices come in the order the tasks ran, so find each by its visitor
        let by = |who: &str| sent.iter().find(|t| t.contains(who)).unwrap();
        // the line says who the call was for; the first line keeps the name from the settings
        assert!(
            by("ada0@").starts_with("New booking: 30-minute call with Sam\n")
                && by("ada0@").contains("\nCall: Phone call\nHost: Alex Example"),
            "{sent:?}"
        );
        assert!(!by("ada1@").contains("Host:") && !by("ada2@").contains("Host:"));
        // cancelling the first says it again
        let saved = std::fs::read_to_string(dir.file()).unwrap();
        let token = serde_json::from_str::<serde_json::Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st, ..) = send(
            &router,
            "POST",
            "/api/cancel",
            "203.0.113.170",
            &[],
            json!({"token": token, "confirm": true}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        shared.jobs.idle().await;
        let sent = texts(&seen);
        let cancelled: Vec<&String> = sent.iter().filter(|t| t.starts_with("Cancelled")).collect();
        assert_eq!(cancelled.len(), 1, "{sent:?}");
        assert!(cancelled[0].contains("\nHost: Alex Example"), "{sent:?}");
    }

    #[tokio::test]
    async fn the_visitors_mail_says_who_the_call_is_with() {
        let dir = TempDir::new("mail-host");
        let smtp = FakeSmtp::start(QUICK).await;
        let s = sample_hosts(&dir);
        let app = app(
            &dir,
            &[
                ("HOST_NAME", "Sam"),
                ("HOSTS_FILE", s.hosts.as_str()),
                ("PHOTOS_DIR", s.photos.as_str()),
            ],
            Some(smtp.port),
            Limits::default(),
        );
        let router = router(app.clone());
        let all = open_starts(&router).await;
        for (i, host) in [Some("alex"), None].into_iter().enumerate() {
            let mut body = json!({"start": all[i], "name": "Zed", "email": format!("zed{i}@example.com"),
                                  "mode": "phone", "phone": "555 0100 4242"});
            if let Some(h) = host {
                body["host"] = json!(h);
            }
            let from = format!("203.0.113.{}", 180 + i);
            let (st, _, r) = send(&router, "POST", "/api/book", &from, &[], body).await;
            assert_eq!(st, StatusCode::OK, "{r}");
        }
        let mail = smtp.messages();
        assert_eq!(mail.len(), 4);
        // owner, visitor, owner, visitor
        let (named, plain) = (&mail[1], &mail[3]);
        assert!(named.contains("To: zed0@example.com"), "{named}");
        assert!(
            named.contains("Your 30-minute call with Alex Example is booked")
                && named.contains("Alex Example will call you"),
            "{named}"
        );
        assert!(plain.contains("To: zed1@example.com"), "{plain}");
        assert!(
            plain.contains("Your 30-minute call with Sam is booked")
                && plain.contains("Sam will call you")
                && !plain.contains("Alex"),
            "{plain}"
        );
    }

    #[tokio::test]
    async fn google_gets_the_hosts_name_in_the_title_and_the_host_as_a_second_guest() {
        let fake = std::sync::Arc::new(crate::gcal::tests::Fake::default());
        let google = crate::gcal::tests::serve(fake.clone()).await;
        let dir = TempDir::new("google-host");
        let s = sample_hosts(&dir);
        let mut shared = app(
            &dir,
            &[
                ("HOST_NAME", "Sam"),
                ("HOSTS_FILE", s.hosts.as_str()),
                ("PHOTOS_DIR", s.photos.as_str()),
            ],
            None,
            Limits::default(),
        );
        std::sync::Arc::get_mut(&mut shared).unwrap().google = Some(google);
        let router = router(shared.clone());
        let all = open_starts(&router).await;
        // (the visitor's address, the host key sent)
        let bookings = [
            ("ada@example.com", Some("alex")),
            ("bob@example.com", Some("sam")),
            ("cy@example.com", None),
            ("dee@example.com", Some("nobody")),
            // the host booking their own link: one invitation, not two
            ("ALEX@example.com", Some("alex")),
        ];
        for (i, (email, host)) in bookings.into_iter().enumerate() {
            let mut body = json!({"start": all[i], "name": "V", "email": email, "mode": "video", "zone": "UTC"});
            if let Some(h) = host {
                body["host"] = json!(h);
            }
            let from = format!("203.0.113.{}", 190 + i);
            let (st, _, r) = send(&router, "POST", "/api/book", &from, &[], body).await;
            assert_eq!(st, StatusCode::OK, "{r}");
        }
        let events: Vec<serde_json::Value> = fake
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("/calendars/"))
            .map(|s| serde_json::from_str(s.split_once(' ').unwrap().1).unwrap())
            .collect();
        assert_eq!(events.len(), 5);
        let guests = |e: &serde_json::Value| -> Vec<String> {
            e["attendees"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["email"].as_str().unwrap().to_owned())
                .collect()
        };
        // the host's name is the title, and the host's address is a guest next to the visitor's
        assert_eq!(events[0]["summary"], "30-minute call with Alex Example");
        assert!(
            events[0]["description"]
                .as_str()
                .unwrap()
                .starts_with("Your 30-minute call with Alex Example.\n")
        );
        assert_eq!(guests(&events[0]), ["ada@example.com", "alex@example.com"]);
        // a host with no address is named, and no second guest is invented
        assert_eq!(events[1]["summary"], "30-minute call with Sam Sample");
        assert_eq!(guests(&events[1]), ["bob@example.com"]);
        // no host, or one the file does not have: as before
        for e in [&events[2], &events[3]] {
            assert_eq!(e["summary"], "30-minute call with Sam");
        }
        assert_eq!(guests(&events[2]), ["cy@example.com"]);
        assert_eq!(guests(&events[3]), ["dee@example.com"]);
        assert_eq!(guests(&events[4]), ["ALEX@example.com"]);
        // the host's address is not in anything the visitor was shown
        assert!(!events[2].to_string().contains("alex@example.com"));
    }
}
