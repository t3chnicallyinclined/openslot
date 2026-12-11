//! openslot: a self-hosted "pick a time" booking page. One binary, no database.
//!
//! `openslot` serves the page and API. `openslot check` validates the settings and prints a summary.
//! `openslot google-auth` does the one-time Google sign-in. Settings are environment variables: see
//! `.env.example`.

mod auth;
mod booking;
mod caldav;
mod config;
mod gcal;
mod hosts;
mod http;
mod ics;
mod limiter;
mod mail;
mod meet;
mod notify;
mod schedule;
mod slack;
mod store;
#[cfg(test)]
mod testutil;
mod web;

use std::process::ExitCode;

use chrono::Utc;

use config::Config;
use store::Taken;

const USAGE: &str = "openslot: a self-hosted booking page\n\n\
    Usage:\n  openslot               serve the page and API (settings come from environment variables)\n  \
    openslot check         check the settings and print a summary\n  \
    openslot google-auth   one-time Google sign-in; prints GOOGLE_REFRESH_TOKEN\n                           (--env-file <path> writes the three GOOGLE_ lines to a new file instead)\n  \
    openslot healthcheck   exit 0 if a running server answers /healthz\n  \
    openslot --version\n\nSee .env.example for every setting.";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
        Some("check") => check(),
        Some("google-auth") => auth::run(&args[1..]).await,
        Some("healthcheck") => healthcheck(),
        Some("--version" | "-V" | "version") => {
            println!("openslot {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("openslot: unknown command {other:?}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// A settings problem: say which setting, and stop.
fn config_error(e: &str) -> ExitCode {
    eprintln!("openslot: configuration error: {e}");
    ExitCode::from(2)
}

/// Logs go to standard error. `RUST_LOG` sets the detail: a level (`debug`), or levels per module
/// (`warn,openslot=debug`).
fn start_logging() {
    use tracing_subscriber::prelude::*;
    let levels = std::env::var("RUST_LOG")
        .ok()
        .and_then(|v| v.parse::<tracing_subscriber::filter::Targets>().ok())
        .unwrap_or_else(|| {
            tracing_subscriber::filter::Targets::new().with_default(tracing::Level::INFO)
        });
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::io::stderr),
        )
        .with(levels)
        .init();
}

async fn serve() -> ExitCode {
    start_logging();

    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    if let Some(dir) = cfg.book_file.parent().filter(|d| !d.as_os_str().is_empty())
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        return config_error(&format!("BOOK_FILE: cannot create {}: {e}", dir.display()));
    }
    let taken = match Taken::open(cfg.book_file.clone()) {
        Ok(t) => t,
        Err(e) => return config_error(&format!("BOOK_FILE: {e}")),
    };
    let mailer = match cfg
        .smtp
        .as_ref()
        .map(|s| mail::Mailer::new(s, &cfg))
        .transpose()
    {
        Ok(m) => m,
        Err(e) => return config_error(&e),
    };
    let google = match cfg
        .google
        .as_ref()
        .map(gcal::Google::from_config)
        .transpose()
    {
        Ok(g) => g,
        Err(e) => return config_error(&e),
    };
    match &cfg.smtp {
        Some(s) => {
            tracing::info!(host = %s.host, port = s.port, reminders_hours = cfg.reminder_hours, "email is on")
        }
        None => tracing::warn!(
            "email is not configured (set SMTP_HOST, MAIL_FROM and MAIL_TO): bookings are saved, but nobody is emailed and there are no reminders"
        ),
    }
    let caldav = match cfg
        .caldav
        .as_ref()
        .map(caldav::CalDav::from_config)
        .transpose()
    {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    tracing::info!(on = google.is_some(), "google calendar");
    tracing::info!(on = caldav.is_some(), "caldav calendar");

    let bind = cfg.bind;
    let (tz, public) = (cfg.tz.name(), cfg.public_url.clone());
    let app = match web::App::new(cfg, mailer, google, caldav, taken, http::Limits::default()) {
        Ok(a) => a,
        Err(e) => return config_error(&e),
    };
    let listener = match tokio::net::TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => return config_error(&format!("BIND: cannot listen on {bind}: {e}")),
    };
    notify::spawn_background(&app);
    tracing::info!(%bind, timezone = tz, public_url = %public, "listening");
    http::serve(listener, app, shutdown()).await;
    tracing::info!("stopped");
    ExitCode::SUCCESS
}

#[cfg(unix)]
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let term = signal(SignalKind::terminate());
    tokio::select! {
        _ = async { match term { Ok(mut t) => { t.recv().await; } Err(_) => std::future::pending().await } } => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("stopping: finishing what is in progress");
}

#[cfg(not(unix))]
async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("stopping: finishing what is in progress");
}

fn check() -> ExitCode {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => return config_error(&e),
    };
    let now = Utc::now();
    let day_names = |w: &schedule::Window| {
        w.days
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    println!("Settings are valid.\n");
    println!("Business:      {}", cfg.business);
    println!("Host:          {}", cfg.host_label());
    println!("Event:         {} ({} minutes)", cfg.event, cfg.minutes);
    println!(
        "Time zone:     {} (it is {} there now)",
        cfg.tz.name(),
        now.with_timezone(&cfg.tz).format("%a %H:%M")
    );
    for w in &cfg.schedule.windows {
        println!(
            "Hours:         {}  {}-{}",
            day_names(w),
            w.start.format("%H:%M"),
            w.end.format("%H:%M")
        );
    }
    let s = &cfg.schedule;
    println!(
        "Booking:       up to {} days ahead, {} hours notice, {} minutes buffer, {}",
        s.days_ahead,
        s.notice.num_hours(),
        s.buffer_minutes,
        if s.max_per_day == 0 {
            "no daily limit".to_owned()
        } else {
            format!("at most {} a day", s.max_per_day)
        }
    );
    println!("Ways to meet:  {}", cfg.modes.names().join(", "));
    println!(
        "Video link:    {}",
        match (&cfg.meet, cfg.google.is_some()) {
            (_, true) => "a Google Meet link for each call",
            (m, _) if m.url.is_empty() => "none (the visitor is told one will be sent)",
            (m, _) if m.jwt.is_some() => "a room for each call, with a signed pass for each side",
            (m, _) if m.per_call() => "a room for each call",
            _ => "one standing link",
        }
    );
    println!("Page address:  {}", cfg.public_url);
    println!("Listens on:    {}", cfg.bind);
    println!(
        "Email:         {}",
        match &cfg.smtp {
            Some(s) => format!(
                "on (server {}:{}); reminders {}",
                s.host,
                s.port,
                if cfg.reminder_hours == 0 {
                    "off".to_owned()
                } else {
                    format!("{} hours before", cfg.reminder_hours)
                }
            ),
            None => "off (bookings are saved but nobody is emailed)".to_owned(),
        }
    );
    println!(
        "Google:        {}",
        if cfg.google.is_some() {
            "on (events, Meet links, busy times)"
        } else {
            "off"
        }
    );
    println!(
        "CalDAV:        {}",
        match &cfg.caldav {
            Some(c) => format!(
                "on (events and busy times, calendar on {})",
                reqwest::Url::parse(&c.url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or_default()
            ),
            None => "off".to_owned(),
        }
    );
    println!(
        "Slack:         {}",
        if cfg.slack_webhook.is_some() {
            "on (a notice for each booking and cancellation)"
        } else {
            "off"
        }
    );
    println!(
        "Bookings API:  {}",
        if cfg.api_token.is_some() {
            "on (GET /api/bookings with the API token)"
        } else {
            "off"
        }
    );
    println!(
        "Hosts:         {}",
        if cfg.hosts.is_empty() {
            "none (one page for everyone)".to_owned()
        } else {
            format!(
                "{}: {} (a link ends ?host=<key>)",
                cfg.hosts.len(),
                cfg.hosts
                    .iter()
                    .map(|h| h.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    );
    println!(
        "Embedding:     {}",
        if cfg.frame_ancestors == "'none'" {
            "not allowed".to_owned()
        } else {
            format!("allowed for {}", cfg.frame_ancestors)
        }
    );
    println!(
        "Client IP:     {}",
        match &cfg.trusted_header {
            Some(h) => format!("read from the {h} header"),
            None => "the connecting address".to_owned(),
        }
    );
    let mut failed = false;
    let starts = match Taken::load(cfg.book_file.clone()) {
        Ok(t) => {
            println!(
                "Bookings file: {} ({} upcoming)",
                cfg.book_file.display(),
                t.upcoming(now.timestamp())
            );
            t.starts()
        }
        Err(e) => {
            println!("Bookings file: PROBLEM: BOOK_FILE: {e}");
            failed = true;
            Vec::new()
        }
    };
    let next: Vec<_> = cfg
        .schedule
        .offered(now, &starts, &[])
        .into_iter()
        .take(3)
        .collect();
    if next.is_empty() {
        println!(
            "\nNo open slots in the next {} days: check BOOK_HOURS, BOOK_BLOCK and BOOK_DAYS.",
            s.days_ahead
        );
        failed = true;
    } else {
        println!("\nNext open slots ({}):", cfg.tz.name());
        for at in next {
            println!("  {}", at.format("%A %B %-d, %-I:%M %p %Z"));
        }
    }
    if cfg.google.is_some() || cfg.caldav.is_some() {
        println!(
            "\nCalendar busy times are not looked up by this command; they are applied when the server runs."
        );
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// For container health checks: a request to the local server's `/healthz`.
fn healthcheck() -> ExitCode {
    use std::io::{Read, Write};
    let port = std::env::var("BIND")
        .ok()
        .and_then(|b| b.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()))
        .unwrap_or(8080);
    let result = (|| -> std::io::Result<bool> {
        let mut s = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_secs(3),
        )?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut head = [0u8; 16];
        s.read_exact(&mut head)?;
        Ok(head.starts_with(b"HTTP/1.1 200"))
    })();
    if matches!(result, Ok(true)) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
