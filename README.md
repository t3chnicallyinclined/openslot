# openslot

openslot is a "pick a time" booking page that you host yourself. A visitor picks a time, gives a name and email, chooses video or phone, and you both get a calendar invite. A link in the email lets them cancel or pick another time. It is one small program with no database and no account, so there is no monthly fee. It is meant for small businesses and solo builders who want a booking page of their own.

![The booking page](docs/screenshot.png)

## Run it in one minute

You need [Docker](https://docs.docker.com/get-docker/). Then:

```sh
docker run -p 8080:8080 -v openslot-data:/data ghcr.io/t3chnicallyinclined/openslot:latest
```

Open <http://localhost:8080>. You get a working page with these defaults: weekdays 09:00 to 17:00 UTC, 30-minute calls, video or phone. Bookings are saved in the `openslot-data` volume.

Without email set up, bookings are saved but nobody is emailed, and the page tells you so (only when you view it on localhost). The next section fixes that.

To change settings, put them in a file called `.env` (start from [`.env.example`](.env.example), it explains every line) and pass it in:

```sh
docker run -p 8080:8080 -v openslot-data:/data --env-file .env ghcr.io/t3chnicallyinclined/openslot:latest
```

Or use Docker Compose, which does the same with a named volume:

```sh
cp .env.example .env     # then edit it
docker compose up -d
```

Not using Docker? Download the binary from the releases page, or build it with `cargo build --release`. It runs on Linux, macOS and Windows. Set the same variables in your shell and run `openslot`. Set `BOOK_FILE` to a path you can write to (the default is `/data/bookings.json`).

Two commands help while you set up:

- `openslot check` reads your settings and prints a plain summary: hours, time zone, the next three open slots, whether email and Google are on. It never prints a secret.
- `openslot --version` and `openslot --help`.

## Make it yours

At minimum, set your name, your time zone and your hours:

```sh
BUSINESS_NAME=Acme Plumbing
HOST_NAME=Sam
TIMEZONE=America/Chicago
PUBLIC_URL=https://book.example.com
BOOK_HOURS=mon-fri 09:00-17:00
```

`TIMEZONE` is any [IANA name](https://en.wikipedia.org/wiki/List_of_tz_database_time_zones). Your hours are read in this zone, and daylight saving is handled for you. Visitors see times in their own browser's zone, with a link to switch to yours.

## Turn on email

With email on, you are told about each booking, the visitor gets a confirmation with a calendar invite and a cancel link, and one reminder goes out before the call. Any provider's SMTP works (your own mail host, Fastmail, Mailgun, Amazon SES, Postmark, and so on). Add this to `.env` with your provider's details:

```sh
SMTP_HOST=smtp.example.com
SMTP_PORT=587
SMTP_USER=your-username
SMTP_PASS=your-password
MAIL_FROM=bookings@example.com
MAIL_TO=you@example.com
```

`MAIL_FROM` is the address emails come from (your provider may require it to be one they know). `MAIL_TO` is where you are told about bookings. Port 587 (the usual one) and 465 are encrypted. Restart, and `openslot check` should say `Email: on`.

The email the visitor gets never repeats what they typed. It has fixed text, the time in their own time zone, and the cancel link. Your copy has their name, email, phone number and note.

`REMINDER_HOURS` (default 24) sets how long before the call the visitor gets one reminder. `0` turns reminders off. A reminder is tried once, and only for calls booked before the reminder window starts.

## Set your hours

```sh
# Weekdays, nine to five
BOOK_HOURS=mon-fri 09:00-17:00

# Longer on some days, short on Friday, and a Saturday morning
BOOK_HOURS=mon-thu 09:00-18:00; fri 09:00-13:00; sat 10:00-12:00

# Specific days
BOOK_HOURS=tue,thu 13:00-17:00

# Close for a day, and for part of a day
BOOK_BLOCK=2026-12-24, 2026-11-30T13:00-15:00

# Rules around the calls: days ahead people can book, least notice in hours,
# length of a call in minutes (15 to 240), free minutes after each call,
# and the most calls in a day (0 = no limit)
BOOK_DAYS=21
BOOK_NOTICE_HOURS=12
SLOT_MINUTES=45
BUFFER_MINUTES=15
MAX_PER_DAY=4
```

Slots start on the grid of `SLOT_MINUTES` from the start of each block of hours. A buffer hides any slot that would start before the gap after a booked call is over.

## Add video links

There are two ways. With neither, the visitor is told you will send a link before the call.

**A standing link.** Set `MEET_URL=https://your-room.example.com/abc`. It goes into every video-call invite and email. It must start with `https://`.

**Google Meet, with Google Calendar.** Each booking becomes an event on your Google Calendar, with its own fresh Meet link, and Google sends the visitor the invite. As a bonus, times you are already busy on that calendar are hidden from the page.

1. In the [Google Cloud console](https://console.cloud.google.com/), create a project, turn on the **Google Calendar API**, set up the OAuth consent screen (your own account as a test user is enough), and create an **OAuth client ID** of type **Desktop app**.
2. On a computer with a web browser, run:

   ```sh
   openslot google-auth --client-id YOUR_ID --client-secret YOUR_SECRET
   ```

   (With Docker: `docker run --rm -it --network host ghcr.io/t3chnicallyinclined/openslot google-auth --client-id ... --client-secret ...`. On macOS and Windows Docker Desktop, download the binary instead, because the browser has to reach the program.)
3. Open the address it prints, sign in, and press Allow. Tick every box: the calendar events permission and the free/busy permission.
4. It prints three lines. Paste them into `.env`:

   ```sh
   GOOGLE_CLIENT_ID=...
   GOOGLE_CLIENT_SECRET=...
   GOOGLE_REFRESH_TOKEN=...
   ```

   Optionally `GOOGLE_CALENDAR=you@example.com` to use a calendar other than your main one.

Busy times are looked up at most once a minute, and checked again for the one slot at the moment someone books. If Google cannot be reached, the page offers your normal hours and the problem is logged. A booking never fails because Google did: the emailed invite is used instead.

## Put it on your site

**As a link.** Point a button at your page, for example `https://book.example.com`.

**In an iframe.** Embedding is off by default. Allow the sites that may embed it, separated by spaces:

```sh
FRAME_ANCESTORS=https://www.example.com https://example.com
```

```html
<iframe src="https://book.example.com" title="Book a call"
        style="width:100%;max-width:880px;height:720px;border:0"></iframe>
```

**With your own front end.** The [API](#the-api) is plain JSON. Set `CORS_ORIGINS=https://www.example.com` to let a page on that site call it from the browser.

**HTTPS.** openslot speaks plain HTTP. For a public site, put a reverse proxy in front that provides HTTPS: [Caddy](https://caddyserver.com/) does it in two lines:

```
book.example.com {
    reverse_proxy localhost:8080
}
```

Then set `PUBLIC_URL=https://book.example.com` (it goes into the cancel links in emails).

Also tell openslot which header your proxy uses to pass on the visitor's real address, so the rate limits count visitors and not the proxy: `TRUSTED_PROXY_HEADER=x-forwarded-for` for Caddy and most proxies (the last entry is the one used), or `cf-connecting-ip` behind Cloudflare. Only name a header your proxy sets itself, because a header from the open internet can be forged. Left empty, the rate limits use the connecting address, which behind a proxy is the proxy.

## All settings

Every setting is an environment variable. A bad value stops the program at start with a message that names it. All are optional unless noted.

| Variable | Default | What it does |
| --- | --- | --- |
| `BUSINESS_NAME` | `My business` | Shown on the page and in emails. |
| `HOST_NAME` | business name | The person taking the call. |
| `EVENT_NAME` | `<SLOT_MINUTES>-minute call` | What is being booked. |
| `SLOT_MINUTES` | `30` | Length of a call, 15 to 240. |
| `TIMEZONE` | `UTC` | Your IANA time zone. Hours and blocks are read in it. |
| `PUBLIC_URL` | `http://localhost:8080` | The page's public address, with no path. Used in cancel links and invite ids. |
| `MODES` | `video,phone` | Ways to meet. Remove one to offer only the other. |
| `BOOK_HOURS` | `mon-fri 09:00-17:00` | Weekly hours. Groups separated by `;`. |
| `BOOK_BLOCK` | none | Days or ranges not offered, separated by commas. |
| `BOOK_DAYS` | `21` | Days ahead people can book, 1 to 365. |
| `BOOK_NOTICE_HOURS` | `12` | Least notice before a call. |
| `BUFFER_MINUTES` | `0` | Free time kept after each booked call. |
| `MAX_PER_DAY` | `0` | Most calls in a day. `0` is no limit. |
| `BOOK_FILE` | `/data/bookings.json` | Where bookings are kept. |
| `MEET_URL` | none | One standing video link for every video call. |
| `SMTP_HOST` | none | Turns email on. Then `MAIL_FROM` and `MAIL_TO` are required. |
| `SMTP_PORT` | `587` | 465 is TLS at once, 587 is STARTTLS, others use TLS when offered. |
| `SMTP_USER`, `SMTP_PASS` | none | Login. Both or neither. |
| `MAIL_FROM` | none | Sender address, or `Name <address>`. |
| `MAIL_TO` | none | Where you are told about bookings. |
| `REMINDER_HOURS` | `24` | Reminder to the visitor this long before the call. `0` is off. |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GOOGLE_REFRESH_TOKEN` | none | Turn on Google Calendar. All three or none. Get them with `openslot google-auth`. |
| `GOOGLE_CALENDAR` | `primary` | Which calendar to use. |
| `ACCENT_COLOR` | `#2563eb` | Button and highlight colour. |
| `LOGO_URL` | none | An `https://` image shown at the top of the page. |
| `HIDE_CREDIT` | `false` | `true` leaves the small "openslot" link off the page. |
| `BIND` | `0.0.0.0:8080` | Address and port to listen on. |
| `TRUSTED_PROXY_HEADER` | none | Header that carries the real client address, when behind a proxy. |
| `FRAME_ANCESTORS` | none (no embedding) | Sites allowed to embed the page, separated by spaces. |
| `CORS_ORIGINS` | none | Sites allowed to call the API from a browser, separated by commas. |
| `RUST_LOG` | `info` | Log detail. |

## The API

The page uses this API, and you can use it to build your own. Times are RFC 3339 in UTC. Errors are JSON like `{"ok":false,"message":"..."}`. Bodies are limited to 16 KiB.

**`GET /api/config`** returns the page settings:

```json
{"business":"Acme","host":"Sam","event":"30-minute call","minutes":30,"tz":"America/Chicago",
 "modes":["video","phone"],"accent":"#2563eb","logo":"","credit":true,"email":true}
```

`email` is `false` when SMTP is not set up.

**`GET /api/slots`** returns the open times, grouped by day in the host's zone:

```json
{"tz":"America/Chicago","minutes":30,"days":[
  {"date":"2026-12-01","label":"Tue, Dec 1","slots":[{"start":"2026-12-01T15:00:00Z","label":"9:00 AM"}]}]}
```

`start` is what you send back to book. `label` is in the host's zone.

**`POST /api/book`** with JSON:

```json
{"start":"2026-12-01T15:00:00Z","name":"Ada","email":"ada@example.com",
 "mode":"phone","phone":"+1 555 010 0199","note":"Optional text","zone":"Europe/Paris","website":""}
```

`mode` is `video` or `phone` (optional if only one is on). `phone` is needed for phone calls. `zone` is the visitor's IANA time zone, used to write times in their email (a missing or unknown zone falls back to the host's). `website` is a honeypot and must stay empty. Answers: `200` with `{"ok":true,"message":"Booked.","when":"...","how":"...","email":true}`, `400` with a message naming the field, `409` if the time is no longer free (or that address already has an upcoming call), `429` when rate limited.

**`POST /api/cancel`** with `{"token":"..."}` returns which call the token is for and changes nothing. With `{"token":"...","confirm":true}` it cancels the call. The token is the one in the cancel link (`/?cancel=<token>`). Answers `200`, or `404` if no upcoming call matches.

**`GET /healthz`** returns `ok`.

Limits: 6 booking attempts per address per hour, 60 slot reads per minute, 20 cancel requests per ten minutes.

## What it stores

One JSON file (`BOOK_FILE`), rewritten whole each time it changes. For each upcoming call:

```json
[{"start":1796050800,"email":"ada@example.com","name":"Ada","token":"3f9c...32 hex characters",
  "zone":"Europe/Paris","phone_call":true}]
```

- The start time, the visitor's name and email, and the secret cancel token.
- A few small extras so later emails are right: the visitor's time zone name, whether the call is by phone, the video link, a "reminder sent" flag, and the ids of the Google event or emailed invite (so a cancel can remove them).
- Only if there is neither email nor Google, the phone number and note too, because otherwise nobody could read them.

Calls are dropped from the file a week after they happen, or when cancelled. Nothing else is stored: no passwords, no payment details, no analytics, no cookies. Names, emails, notes and tokens are never written to the log. See [SECURITY.md](SECURITY.md).

A file that exists but cannot be read stops the program at start, so a damaged file is never silently replaced by an empty one.

## What it doesn't do

- One host and one kind of call. No team calendars, no round-robin, no several event types.
- No payments.
- No accounts or login for visitors.
- It checks your busy times only through Google Calendar. Other calendars are not read.
- One visitor email can have one upcoming call at a time.
- It does not send an SMS.

## Develop

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo run -- check
```

The page is plain HTML, CSS and JavaScript in `assets/`, built into the program. There is no build step.

## Credits

openslot comes from [Tristech](https://tristech.io). It was designed by its founder and written with AI coding agents.

## License

MIT. See [LICENSE](LICENSE).
