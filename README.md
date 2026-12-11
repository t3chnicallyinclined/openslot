# openslot

openslot is a "pick a time" booking page that you host yourself. A visitor picks a time, gives a name and email, chooses video or phone, and you both get a calendar invite. A link in the email lets them cancel or pick another time. It is one small program with no database and no account, so there is no monthly fee. It is meant for small businesses and solo builders who want a booking page of their own.

![The booking page](docs/screenshot.png)

It works on a phone as well, and a link can name a person, so the page shows who the call is with (see "A page for each person"):

<img src="docs/screenshot-mobile.png" width="270" alt="The booking page on a phone, with a person's photo, name and a line from them above the calendar">

## Run it in one minute

You need [Docker](https://docs.docker.com/get-docker/). Then:

```sh
docker run -p 127.0.0.1:8080:8080 -v openslot-data:/data ghcr.io/t3chnicallyinclined/openslot:latest
```

Open <http://localhost:8080>. The port is published on this machine only; to let the public in, put a reverse proxy in front (see "Put it on your site"). You get a working page with these defaults: weekdays 09:00 to 17:00 UTC, 30-minute calls, video or phone. Bookings are saved in the `openslot-data` volume.

Without email set up, bookings are saved but nobody is emailed, and the page tells you so (only when you view it on localhost). The next section fixes that.

To change settings, put them in a file called `.env` (start from [`.env.example`](.env.example), it explains every line) and pass it in:

```sh
docker run -p 127.0.0.1:8080:8080 -v openslot-data:/data --env-file .env ghcr.io/t3chnicallyinclined/openslot:latest
```

Or use Docker Compose, which does the same with a named volume:

```sh
cp .env.example .env     # then edit it
docker compose up -d
```

Not using Docker? Download the binary from the releases page, or build it with `cargo build --release`. It runs on Linux, macOS and Windows. Set the same variables in your shell and run `openslot`. Set `BOOK_FILE` to a path you can write to (the default is `/data/bookings.json`).

Two commands help while you set up:

- `openslot check` reads your settings and prints a plain summary: hours, time zone, the next three open slots, whether email and a calendar are on. It never prints a secret.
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

There are three ways. With none of them, the visitor is told you will send a link before the call.

**A standing link.** Set `MEET_URL=https://your-room.example.com/abc`. It goes into every video-call invite and email. It must start with `https://`.

**A room for every call.** Put `{room}` in the address: `MEET_URL=https://meet.example.com/{room}`. Each video call then gets a room of its own, with a random name nobody can guess, so one visitor cannot walk into another's call. This works with any video service that makes a room from the name in the address, such as Jitsi Meet.

If you run your own Jitsi Meet with token sign-in, add the secret and the app id you gave it:

```
MEET_URL=https://meet.example.com/{room}
MEET_JWT_SECRET=the-secret-your-video-server-checks
MEET_JWT_ISSUER=your-app-id
```

Each link then carries a signed pass (a JWT) for that one room. The visitor's pass makes them a plain participant. Yours, on your own invite or calendar entry, makes you the moderator and carries your `HOST_NAME` or business name. Both passes stop opening the room two hours after the call was due to end, and neither opens any other room. If the room name has more around it, as in `/acme-{room}`, the pass names the whole of it. `MEET_JWT_AUDIENCE` (default `jitsi`) and `MEET_JWT_SUBJECT` (default `*`) are there if your server expects other values. The moderator mark is the `context.user.moderator` claim; whether your server acts on it depends on how it is set up.

**Google Meet, with Google Calendar.** Each booking becomes an event on your Google Calendar, with its own fresh Meet link, and Google sends the visitor the invite. As a bonus, times you are already busy on that calendar are hidden from the page.

1. In the [Google Cloud console](https://console.cloud.google.com/), create a project, turn on the **Google Calendar API**, set up the OAuth consent screen (your own account as a test user is enough), and create an **OAuth client ID** of type **Desktop app**.
2. On a computer with a web browser, run:

   ```sh
   export GOOGLE_CLIENT_ID=YOUR_ID
   export GOOGLE_CLIENT_SECRET=YOUR_SECRET
   openslot google-auth
   ```

   The two values are read from the environment, so the secret does not end up in your shell history or in the process list. (With Docker: `docker run --rm -it --network host -e GOOGLE_CLIENT_ID -e GOOGLE_CLIENT_SECRET ghcr.io/t3chnicallyinclined/openslot google-auth`. On macOS and Windows Docker Desktop, download the binary instead, because the browser has to reach the program.)
3. Open the address it prints, sign in, and press Allow. Tick every box: the calendar events permission and the free/busy permission.
4. It prints three lines. Paste them into `.env`:

   ```sh
   GOOGLE_CLIENT_ID=...
   GOOGLE_CLIENT_SECRET=...
   GOOGLE_REFRESH_TOKEN=...
   ```

   Optionally `GOOGLE_CALENDAR=you@example.com` to use a calendar other than your main one.

   If you would rather the refresh token never appear on the screen (a shared terminal, a screen recording, a log), add `--env-file`:

   ```sh
   openslot google-auth --env-file google.env
   ```

   It then writes the same three lines to `google.env` and prints only `Wrote google.env`. The file must not exist yet (an existing file is never overwritten), and on Linux and macOS only you can read it. Add its lines to your `.env`, or pass the file to Docker with `--env-file`, and delete it when you are done.

Busy times are looked up at most once a minute, and checked again for the one slot at the moment someone books. If Google cannot be reached, the page offers your normal hours and the problem is logged. A booking never fails because Google did: the emailed invite is used instead.

## Use your own calendar (CalDAV)

If you would rather not use Google, openslot can work with any calendar server that speaks CalDAV: the calendar that comes with a self-hosted mail suite, Nextcloud, Radicale, Baikal and others. It does two things:

- Each booking is put on that calendar as an event, with the visitor's name, email, phone number and note in it. It is removed if the call is cancelled.
- Times you are already busy on that calendar are hidden from the page.

The visitor still gets their invite by email from openslot, so set up email as well. Your own email about the booking then says the call is on your calendar and carries no attachment.

Set three values in `.env`:

```sh
CALDAV_URL=https://mail.example.com/dav/cal/you/default/
CALDAV_USER=you@example.com
CALDAV_PASSWORD=...
```

`CALDAV_URL` is the address of one calendar, not of the server. Your calendar app or your server's documentation shows it; it usually ends with the calendar's name. It must start with `https://`, because the password is sent to it. If your server offers app passwords, make one for openslot instead of using your main password.

There is no video link from a calendar like this, so set `MEET_URL` if you take video calls. Use Google or CalDAV, not both.

Busy times are asked for with the standard free/busy report, at most once a minute, and again for the one slot at the moment someone books. An event you marked as "free" does not hide a slot. If the calendar cannot be reached, the page offers your normal hours and the problem is logged. A booking never fails because the calendar did: you get the emailed invite instead.

## Get a Slack notice

openslot can post one short message to a Slack channel when a call is booked and when one is cancelled. In Slack, make an [incoming webhook](https://api.slack.com/messaging/webhooks) for the channel and put its address in `.env`:

```sh
SLACK_WEBHOOK_URL=https://hooks.slack.com/services/...
```

It must start with `https://hooks.slack.com/`, or openslot refuses to start and says so. The address is a secret: anyone who has it can post to your channel. It is never written to the log, and neither is anything Slack answers beyond the status code.

A message says what happened, the visitor's name and email, the start time in your time zone, whether it is a video or phone call, who the call is with (`Host:`, see "A page for each person") if it was booked from a person's link, the video link if there is one, and the reference (`Ref:`, see below) if there is one. It does not include the phone number or the note. What the visitor typed has `&`, `<` and `>` written out, so a name cannot turn into a Slack link or a mention.

The message is sent after the visitor has their answer, so Slack being slow or down never holds a booking up. It is tried at most twice, with 10 seconds for each try. If both fail, the booking stands and one line with the status goes in the log.

## Pass a reference along with a booking

If you send people to the booking page from somewhere you want to track (a campaign, a form, a person), put a reference on the address:

```
https://book.example.com/?ref=spring-mailing-42
```

The page passes it on with the booking. It may be 1 to 200 letters, digits, and the characters `. _ : ~ -`; anything else is ignored without a word, and the booking is made as usual. The visitor never sees it: it is not on the page, and not in any email to them. It is kept with the booking (and with its cancellation) and appears in the Slack notice and in the bookings API below.

## A page for each person

If more than one person takes calls, give each of them their own link. Make a small JSON file with one entry for each person, and point `HOSTS_FILE` at it:

```json
[
  {"key": "alex", "name": "Alex Example", "title": "Growth lead",
   "intro": "Happy to talk it through.", "photo": "alex.jpg", "email": "alex@example.com"},
  {"key": "sam", "name": "Sam Sample"}
]
```

```sh
HOSTS_FILE=/data/hosts.json
PHOTOS_DIR=/data/photos
```

Then `https://book.example.com/?host=alex` shows Alex's round photo, "Book a call with Alex Example", their title and their line above the calendar. The browser tab and the preview of the link in a chat say the same. A reference works alongside it: `?host=alex&ref=spring-mailing-42`.

- **key** is the part after `?host=`: 1 to 40 characters, only `a-z`, `0-9` and `-`, and different for each person. **name** is the only other thing you must give.
- **name** and **title** are up to 80 characters and **intro** up to 280, each on one line. Anything you leave out is simply not shown. With no photo the page shows the person's initials in a circle.
- **photo** is the name of a file inside `PHOTOS_DIR`: letters `a-z`, digits and `-`, then `.jpg`, `.jpeg`, `.png` or `.webp`, no bigger than 2 MB. openslot serves those files, and only those, at `/photos/<file>`, for a day at a time. There is no listing of the folder.
- **email** is the person's own address. It is never shown on the page or in the API. With Google Calendar on, it is added as a guest to the event, so the call is on their calendar too (see "Who sees what").
- The file is read when openslot starts, so restart it after a change. A mistake stops the start with a message that names the entry, such as `HOSTS_FILE: host 2 ("sam"): name is missing`. Other fields in an entry are ignored.

A link with no `host`, or with a key that is not in the file, shows the ordinary page, in the name of `HOST_NAME`. A booking made from a person's link remembers who it was for. The page, the confirmation and reminder emails and the Google event then say "with Alex Example" instead of `HOST_NAME`, the Slack notice has a `Host:` line, and the bookings API gives the key. Your own email about the booking is about the visitor and does not change. Every call still lands on the one calendar you set up: this is a different face on the same page, not a team calendar.

`GET /api/hosts/<key>` gives the same card to a page of your own (see "The API").

## Read bookings from another program

A program of yours can ask openslot what has been booked or cancelled. This is off until you set a token. Make a long random one (at least 32 characters, no spaces):

```sh
API_TOKEN=put-a-long-random-value-here
```

Then ask for what changed after a time, with the token in an `Authorization` header (see "The API" for the answer):

```sh
curl -H "Authorization: Bearer $API_TOKEN" "https://book.example.com/api/bookings?since=0"
```

Keep the largest `updated_at` you were given and ask again from it: you get exactly what is new, nothing twice and nothing missed. The answer has no names or email addresses, only the reference you put on the address, so you can tell whose booking it is. With no `API_TOKEN` the address answers `404`, as if it did not exist.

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

Also tell openslot which header your proxy uses to pass on the visitor's real address, so the rate limits count visitors and not the proxy: `TRUSTED_PROXY_HEADER=x-forwarded-for` for Caddy and most proxies (the last entry is the one used), or `cf-connecting-ip` behind Cloudflare. Left empty, the rate limits use the connecting address, which behind a proxy is the proxy.

The header is believed only when the connection itself comes from a proxy you can trust: this machine (loopback), a private network address (10.x, 172.16 to 31.x, 192.168.x, fc00::/7, link-local), or a network you list in `TRUSTED_PROXIES` (for example `TRUSTED_PROXIES=203.0.113.0/24`). A request from any other address is counted under its own address, whatever header it carries, so a visitor cannot invent a fresh identity for each request. If your proxy reaches openslot from a public address, for example a cloud load balancer, list it in `TRUSTED_PROXIES`. IPv6 visitors are counted by their /64 network.

The compose file publishes the port on `127.0.0.1` only, so the proxy on the same machine is the only way in. Change that to `"8080:8080"` only if you mean to let the whole network reach openslot directly.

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
| `MEET_URL` | none | One standing video link for every video call, or, with `{room}` in it, a pattern that gives each call its own room. |
| `MEET_JWT_SECRET` | none | Signs a pass for each call's room into the links (HS256, the form Jitsi Meet checks). Needs `{room}` in `MEET_URL` and `MEET_JWT_ISSUER`. |
| `MEET_JWT_ISSUER` | none | The app id your video server expects (`iss`). |
| `MEET_JWT_AUDIENCE`, `MEET_JWT_SUBJECT` | `jitsi`, `*` | The `aud` and `sub` claims of a pass. |
| `SMTP_HOST` | none | Turns email on. Then `MAIL_FROM` and `MAIL_TO` are required. |
| `SMTP_PORT` | `587` | 465 is TLS at once, 587 is STARTTLS. With `SMTP_USER` set, every other port also requires STARTTLS. Without a login, other ports use TLS when the server offers it (fine for a local relay). |
| `SMTP_USER`, `SMTP_PASS` | none | Login. Both or neither. |
| `MAIL_FROM` | none | Sender address, or `Name <address>`. |
| `MAIL_TO` | none | Where you are told about bookings. |
| `REMINDER_HOURS` | `24` | Reminder to the visitor this long before the call. `0` is off. |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GOOGLE_REFRESH_TOKEN` | none | Turn on Google Calendar. All three or none. Get them with `openslot google-auth`. |
| `GOOGLE_CALENDAR` | `primary` | Which calendar to use. |
| `CALDAV_URL`, `CALDAV_USER`, `CALDAV_PASSWORD` | none | Turn on your own CalDAV calendar. All three or none, and not together with Google. `CALDAV_URL` is the `https://` address of one calendar. |
| `SLACK_WEBHOOK_URL` | none | Posts a notice to Slack for each booking and cancellation. Must start with `https://hooks.slack.com/`. A secret. |
| `API_TOKEN` | none | Turns on `GET /api/bookings` for a program that polls. At least 32 characters, no spaces. A secret. Unset, the address answers `404`. |
| `HOSTS_FILE` | none | A JSON file of the people a link can name with `?host=<key>`. Read at start. See "A page for each person". |
| `PHOTOS_DIR` | none | A folder whose `.jpg`, `.jpeg`, `.png` and `.webp` files (2 MB at most, lower-case names) are served at `/photos/<file>`. A host's `photo` must be in it. |
| `ACCENT_COLOR` | `#2563eb` | Button and highlight colour. |
| `LOGO_URL` | none | An `https://` image shown at the top of the page. Visitors' browsers load it from that site. |
| `HIDE_CREDIT` | `false` | `true` leaves the small "openslot" link off the page. |
| `BIND` | `0.0.0.0:8080` | Address and port to listen on. |
| `TRUSTED_PROXY_HEADER` | none | Header that carries the real client address, when behind a proxy. Believed only from a trusted peer (below). |
| `TRUSTED_PROXIES` | none | Extra networks (`203.0.113.0/24`, `2001:db8::/32`, or single addresses, separated by spaces or commas) whose connections may set that header. Loopback and private addresses are always trusted. |
| `MAX_BOOKINGS_PER_HOUR` | `20` | Most new bookings per hour across all visitors. `0` is no ceiling. Answers `429` when reached. |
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

**`GET /api/hosts/<key>`** returns the card of one person from `HOSTS_FILE`, for a page of your own. It is public, and never has the person's email address:

```json
{"key":"alex","name":"Alex Example","title":"Growth lead","intro":"Happy to talk it through.",
 "photo_url":"https://book.example.com/photos/alex.jpg"}
```

All five names are always there; `title`, `intro` and `photo_url` are `null` when the person has none. `photo_url` starts with `PUBLIC_URL`. A key that is not in the file answers `404`. The photo itself is `GET /photos/<file>`: an image with `Cache-Control: public, max-age=86400`, and `404` for anything else.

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

`mode` is `video` or `phone` (optional if only one is on). `phone` is needed for phone calls. `zone` is the visitor's IANA time zone, used to write times in their email (a missing or unknown zone falls back to the host's). `website` is a honeypot and must stay empty. `ref` is optional: a reference of 1 to 200 characters from letters, digits and `. _ : ~ -`; any other value is ignored, not an error. `host` is optional too: the key of a person in `HOSTS_FILE`; a key that is not in the file, or any other kind of value, is ignored, not an error. Answers: `200` with `{"ok":true,"message":"Booked.","when":"...","how":"...","email":true}`, `400` with a message naming the field, `409` if the time is no longer free (or that address already has an upcoming call), `429` when rate limited, and `503` if the booking could not be saved or nobody could be told about it (then nothing is booked and the time stays open).

**`POST /api/cancel`** with `{"token":"..."}` returns which call the token is for and changes nothing. With `{"token":"...","confirm":true}` it cancels the call. The token is the one in the cancel link (`/?cancel=<token>`). Answers `200`, `404` if no upcoming call matches, or `503` if the change could not be saved (then the call is still booked).

**`GET /api/bookings?since=<unix seconds>`** lists the calls that have changed after that time. It needs `API_TOKEN` to be set and the header `Authorization: Bearer <API_TOKEN>`:

```json
{"bookings":[
  {"id":"9f2c1d0e5a7b4c3d8e6f0a1b2c3d4e5f","ref":"spring-mailing-42","host":"alex","starts_at":1796050800,
   "ends_at":1796052600,"state":"booked","updated_at":1795900000},
  {"id":"0a1b2c3d4e5f60718293a4b5c6d7e8f9","ref":null,"host":null,"starts_at":1796137200,
   "ends_at":1796139000,"state":"canceled","updated_at":1795900123}]}
```

- `id` names the booking for good: the same id comes back when it is cancelled. It is not the cancel token. `ref` is the reference it was booked with, or `null`. `host` is the key of the person whose link it was booked from (`?host=`), or `null`; a cancelled call keeps it.
- `starts_at` and `ends_at` are Unix seconds. `state` is `booked` or `canceled`. `updated_at` is when it last changed (booked, or cancelled). Each change has a stamp of its own, so asking again with `since` set to the largest `updated_at` you have seen gives you everything newer, once.
- Oldest change first, at most 500 in one answer. If there are more, the answer also has `"more":true`: ask again from the last `updated_at`. A call being booked is listed when it is finished, not before. `since` left out means 0.
- No names, email addresses, phone numbers or notes are in it.
- A missing or wrong token is a bare `401` with no body. `404` when `API_TOKEN` is not set. `400` when `since` is not a whole number. `429` after 120 requests a minute from one address. Calls booked before this was added (0.4.0) are not listed.

**`GET /healthz`** returns `ok`.

Limits: 6 booking attempts per address per hour (an IPv6 address counts as its /64), 60 slot reads and 60 host card reads per minute, 20 cancel requests per ten minutes, 120 bookings API reads per minute, and `MAX_BOOKINGS_PER_HOUR` (default 20) new bookings per hour in total, which answers `429` for everyone once it is reached. A request must send its headers within 10 seconds and its body within 10 seconds, and no request may take longer than 90 seconds. Every `/api` answer carries `Cache-Control: no-store`. The page's own files carry an `ETag`, so a browser that already has them is answered `304` with no body.

## What it stores

One JSON file (`BOOK_FILE`), rewritten whole each time it changes (a new file is written, synced to disk and then swapped in, so a crash never leaves half a file). For each upcoming call:

```json
[{"start":1796050800,"email":"ada@example.com","name":"Ada","token":"3f9c...32 hex characters",
  "zone":"Europe/Paris","phone_call":true}]
```

- The start time, the visitor's name and email, and the secret cancel token.
- A few small extras so later emails are right: the visitor's time zone name, whether the call is by phone, the video link, a "reminder sent" flag, a "still being booked" flag that is there only for the few seconds until the emails are out, and the ids of the calendar event or emailed invite (so a cancel can remove them).
- Only if there is neither email nor a calendar, the phone number and note too, because otherwise nobody could read them.
- For the bookings API: an id, the reference and the host key from the page address if there were any, and the time of the last change.

When a call is cancelled, the visitor's name, email, phone number, note, video link and cancel token are removed from the file at once. What stays is a small marker (the time, the id, the reference, the host key, and that it was cancelled) so the bookings API can report the cancellation. A call that has finished, cancelled or not, is removed within a minute of being more than seven days past (the server checks once a minute and rewrites the file when it removes something). Nothing else is stored: no passwords, no payment details, no analytics, no cookies. Names, emails, notes and tokens are never written to the log, nor is the Slack address or the API token, and neither is the text of any mail server or Google error (only a status code or error class). See [SECURITY.md](SECURITY.md).

### Who sees what, and what leaves your server

- **Your address.** The visitor sees your `MAIL_TO` address: it is the Reply-To on their emails and the organiser on the calendar invite. With Google on, they also see the address of the Google account that owns the calendar, as the organiser of the Google invite. Use an address you are happy to show.
- **Google.** With Google on, the visitor's email address is sent to Google as a guest of the event, and Google sends them its own invite. The event title, time and the cancel link go with it. The visitor's name, phone number and note are not sent. If the booking came from a person's link and that person has an `email` in `HOSTS_FILE`, that address goes to Google as a second guest of the same event, and the event is titled with their name.
- **Your own calendar.** With CalDAV on, the event on your calendar holds the visitor's name, email address, phone number, note and the cancel link, the same details as your email about the booking. They go to the server in `CALDAV_URL` and nowhere else.
- **Your logo.** If you set `LOGO_URL`, the visitor's browser loads that image from the other site, which then sees their address and the page address. Leave it empty to load nothing from other origins. (The page's content security policy allows exactly that one origin for images.)
- **Email.** Mail goes through the SMTP server you configure, so that provider sees it.
- **Slack.** With `SLACK_WEBHOOK_URL` set, the visitor's name and email address, the time, the kind of call, the video link, the reference and the name of the person whose link it was go to Slack in the notice. Not the phone number or the note.

A file that exists but cannot be read stops the program at start, so a damaged file is never silently replaced by an empty one.

### One server per file, and stopping it

- **One server.** Next to the bookings file the server keeps an empty `bookings.json.lock` and holds a lock on it while it runs. A second server pointed at the same file refuses to start, because two of them would undo each other's bookings. (`openslot check` only reads, so it works while the server runs.)
- **Stopping.** When it is told to stop (`docker stop`, Ctrl-C, a `SIGTERM`), it takes no new connections, answers the requests in progress and sends the emails of any booking it has already made, then exits. That takes a moment, 25 seconds at the very most, so give it 30 before anything kills it: the compose file here sets `stop_grace_period: 30s`, and 30 seconds is already the default in Kubernetes.
- **If it is killed anyway** (a power cut, a kill after too short a wait) while a booking was half made, the time stays held and the next start emails you a "Please check" message with that visitor's name and address, because their confirmation may not have gone out.
- **If the disk is full or read-only**, a booking or cancellation that cannot be written is refused with an error. The visitor is never told "booked" for a call that would be forgotten at the next restart.

## What it doesn't do

- One calendar and one kind of call. A link can name a person, but every call lands on the same calendar: no team calendars, no round-robin, no several event types.
- No payments.
- No accounts or login for visitors.
- It checks your busy times on one calendar: Google Calendar or one CalDAV calendar. Other calendars are not read.
- One person can have one upcoming call at a time. Addresses that reach the same inbox count as one: a `+tag` is ignored, and for Gmail the dots are ignored and `googlemail.com` is the same as `gmail.com`. Addresses with a quoted part (`"like this"@example.com`) are refused.
- It does not send an SMS.

## Develop

Needs Rust 1.89 or newer.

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
