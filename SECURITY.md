# Security

## Reporting a problem

Please do not open a public issue for a security problem. Use GitHub's private reporting instead:
open the repository's **Security** tab and choose **Report a vulnerability**. Include what you
found, the steps to reproduce it, and the version (`openslot --version`). You will get an answer
as soon as the maintainer can read it. There is no bug bounty.

Fixes are released as a new version tag. Only the latest release is supported.

## What openslot stores

In one JSON file (`BOOK_FILE`, `/data/bookings.json` in Docker), for each upcoming call:

- the start time, the visitor's name and email address, and the secret cancel token;
- the visitor's time zone name, a flag that says the reminder was sent, and whether the call is
  video or phone;
- the Google Calendar event id and invite id, if Google or email invites are on;
- the video link used for the call, if there is one.

Only when no email and no Google is configured (so there is nowhere else to send them), the file
also keeps the visitor's phone number and note, so the owner can read them there.

Calls are removed from the file a week after they happen, or when they are cancelled. The file is
created readable only by its owner on Linux and macOS.

## What it does not store

No payment details, no passwords, no accounts, no analytics, no cookies. Visitor details are never
written to the log. The page loads nothing from other sites (no fonts, scripts or trackers).

## What it sends

- Email through the SMTP server you set, to you and to the visitor. The visitor's copy has fixed
  text, the time and a cancel link; it never repeats what they typed.
- Requests to Google (`oauth2.googleapis.com`, `www.googleapis.com`) only when Google is on.

## Secrets

`SMTP_PASS`, `GOOGLE_CLIENT_SECRET` and `GOOGLE_REFRESH_TOKEN` are read from the environment and
are never printed by the server or by `openslot check`. Keep your `.env` file out of version
control. `openslot google-auth` prints the refresh token once, on your terminal, by design.

## Protections built in

- A strict Content-Security-Policy with no inline script. The page cannot be embedded in other
  sites unless you list them in `FRAME_ANCESTORS`.
- Rate limits per client address on booking, listing times and cancelling.
- Cancel links carry 128 random bits, are compared in constant time, and need a second click so
  that mail scanners that open links cancel nothing.
- A forwarded-for header is believed only if you name it in `TRUSTED_PROXY_HEADER`.
- Request bodies are capped at 16 KiB, and every typed field is length-limited and stripped of
  control characters before it is used in an email header or invite.
