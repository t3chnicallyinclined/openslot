# Security

## Reporting a problem

Please do not open a public issue for a security problem. Use GitHub's private reporting instead:
open the repository's **Security** tab and choose **Report a vulnerability**. Include what you
found, the steps to reproduce it, and the version (`openslot --version`). You will get an answer
as soon as the maintainer can read it. There is no bug bounty.

Fixes are released as a new version tag. Only the latest release is supported.

## What openslot stores

In one JSON file (`BOOK_FILE`, `/data/bookings.json` in Docker), for each call:

- the start time, the visitor's name and email address, and the secret cancel token;
- the visitor's time zone name, a flag that says the reminder was sent, a flag that is set only for
  the few seconds a booking takes to finish, and whether the call is video or phone;
- the calendar event id and invite id, if a calendar or email invites are on;
- the visitor's video link for the call, if there is one. With signed passes (`MEET_JWT_SECRET`) that
  link holds the visitor's pass for the one room, which stops opening the room two hours after the call; the host's link
  is never written to the file.

Only when no email and no calendar is configured (so there is nowhere else to send them), the file
also keeps the visitor's phone number and note, so the owner can read them there.

A call is removed when it is cancelled. A finished call stays for seven days and is then removed:
the server checks once a minute and rewrites the file when it removes something. The file is
created readable only by its owner on Linux and macOS.

## What it does not store

No payment details, no passwords, no accounts, no analytics, no cookies. Visitor details are never
written to the log, and neither is the text of an SMTP or Google error (the log has a status code
or an error class only, because such text can repeat an email address).

## What leaves the server, and who sees what

- **Email** goes through the SMTP server you set, so that provider sees it. The visitor's copy has
  fixed text, the time and a cancel link; it never repeats what they typed. With a login
  (`SMTP_USER`), TLS is required on every port.
- **The visitor sees your `MAIL_TO` address.** It is the Reply-To of their emails and the
  organiser of the calendar invite. With Google on they also see the address of the Google
  account that owns the calendar, as the organiser of the Google invite.
- **Google** (`oauth2.googleapis.com`, `www.googleapis.com`) is contacted only when Google is on.
  The visitor's email address is sent to Google as a guest of the event, and Google then sends
  them its own invite. The title, the time and the cancel link go with it. The visitor's name,
  phone number and note are not sent.
- **Your own calendar** (the server in `CALDAV_URL`) is contacted only when CalDAV is on. The
  event put there holds the visitor's name, email address, phone number, note and the cancel
  link, as the owner's email does. The login is sent only to that address, over TLS, and
  redirects are not followed, so it cannot be passed on to another host. A stored event name
  that this program did not make is never used in a request.
- **`LOGO_URL`** makes the visitor's browser load an image from another origin, which then sees
  the visitor's address and the page address. The content security policy allows exactly that one
  origin for images. Leave it empty to load nothing from other origins. The page loads no fonts,
  scripts or trackers.

## Secrets

`SMTP_PASS`, `GOOGLE_CLIENT_SECRET`, `GOOGLE_REFRESH_TOKEN`, `CALDAV_PASSWORD` and `MEET_JWT_SECRET` are read from the environment and
are never printed by the server or by `openslot check`. Keep your `.env` file out of version
control. `openslot google-auth` reads the client id and secret from the environment (or, if you
prefer, from `--client-id` and `--client-secret`, which are visible in the process list and shell
history), and prints the refresh token once, on your terminal, by design.

## Protections built in

- A strict Content-Security-Policy with no inline script. The page cannot be embedded in other
  sites unless you list them in `FRAME_ANCESTORS`.
- Rate limits per client address on booking, listing times and cancelling (IPv6 clients by their
  /64), a table that cannot grow past a fixed size, and a site-wide ceiling on new bookings per
  hour (`MAX_BOOKINGS_PER_HOUR`).
- A forwarded-for header is believed only when you name it in `TRUSTED_PROXY_HEADER` and the
  connection itself comes from this machine, a private network address, or `TRUSTED_PROXIES`.
  The compose file publishes the port on `127.0.0.1` only.
- One upcoming call per inbox: `+tag`, Gmail dots and `googlemail.com` do not make a new person,
  and quoted addresses are refused.
- Cancel links carry 128 random bits, are compared in constant time, and need a second click so
  that mail scanners that open links cancel nothing. The page removes the token from the address
  bar as soon as it has read it.
- Request bodies are capped at 16 KiB. Headers must arrive within 10 seconds, bodies within 10
  seconds, and no request may run longer than 90 seconds. Every typed field is length-limited and
  stripped of control characters before it is used in an email header or invite.
- Every `/api` answer is sent with `Cache-Control: no-store`.
