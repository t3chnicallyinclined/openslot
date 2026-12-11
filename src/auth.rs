//! `openslot google-auth`: the one-time Google sign-in, with no extra tools.
//!
//! This is the "installed app" loopback flow with PKCE: it prints a consent address, waits on
//! 127.0.0.1 for Google to send the browser back, swaps the code for tokens, and prints the
//! `GOOGLE_REFRESH_TOKEN=` line to paste into `.env`. Nothing is written to disk, unless `--env-file`
//! asks for the three lines to go to a new file instead of the screen.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const SCOPES: &str = "https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/calendar.freebusy";
const USAGE: &str = "Usage: openslot google-auth --client-id <id> --client-secret <secret> [--env-file <path>]\n\
    (or set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET)\n\n\
    With --env-file the three GOOGLE_ lines are written to a new file (it must not exist yet; only you\n\
    can read it) instead of being printed, so the refresh token never appears on the screen.\n\n\
    Use an OAuth client of type \"Desktop app\" from the Google Cloud console, with the Google\n\
    Calendar API turned on. Run this on a computer that has a web browser.";

/// Base64 with the URL-safe alphabet and no padding, as PKCE and signed passes want.
pub(crate) fn b64url(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn challenge(verifier: &str) -> String {
    b64url(Sha256::digest(verifier.as_bytes()).as_ref())
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(b)
}

/// The command line: `--name value` or `--name=value`, falling back to the environment.
fn arg(args: &[String], name: &str, env: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            return Some(v.to_owned());
        }
    }
    std::env::var(env).ok()
}

/// The value of `--name value` or `--name=value`, from the command line only.
fn flag(args: &[String], name: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix(&format!("{name}=")) {
            return Some(v.to_owned());
        }
    }
    None
}

/// Writes the three lines to a file that does not exist yet, readable by its owner only (on Unix).
/// An existing file is never touched.
fn write_env_file(path: &Path, id: &str, secret: &str, refresh: &str) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!(
                "{} already exists; it is not overwritten. Choose a new file name.",
                path.display()
            )
        } else {
            format!("cannot create {}: {e}", path.display())
        }
    })?;
    let text = format!(
        "GOOGLE_CLIENT_ID={id}\nGOOGLE_CLIENT_SECRET={secret}\nGOOGLE_REFRESH_TOKEN={refresh}\n"
    );
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// What the browser asked our loopback listener for: the code, or why not.
fn read_callback(request_line: &str, state: &str) -> Option<Result<String, String>> {
    let path = request_line.strip_prefix("GET ")?.split(' ').next()?;
    let url = reqwest::Url::parse(&format!("http://127.0.0.1{path}")).ok()?;
    let get = |k: &str| {
        url.query_pairs()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.into_owned())
    };
    if get("state").as_deref() != Some(state) {
        return None; // not Google's answer to our request (a favicon, a stray visit)
    }
    if let Some(e) = get("error") {
        return Some(Err(format!("Google said: {e}")));
    }
    get("code").map(Ok)
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, String> {
    loop {
        let (mut sock, _) = listener
            .accept()
            .await
            .map_err(|e| format!("listening: {e}"))?;
        let mut buf = vec![0u8; 4096];
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let found = head
            .lines()
            .next()
            .and_then(|line| read_callback(line, state));
        let (status, body) = match &found {
            Some(Ok(_)) => (
                "200 OK",
                "Done. You can close this tab and go back to the terminal.",
            ),
            Some(Err(_)) => (
                "400 Bad Request",
                "Sign-in was not completed. Go back to the terminal.",
            ),
            None => ("404 Not Found", "Not found."),
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(reply.as_bytes()).await;
        let _ = sock.shutdown().await;
        if let Some(result) = found {
            return result;
        }
    }
}

pub async fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let (Some(id), Some(secret)) = (
        arg(args, "--client-id", "GOOGLE_CLIENT_ID"),
        arg(args, "--client-secret", "GOOGLE_CLIENT_SECRET"),
    ) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let asked = args
        .iter()
        .any(|a| a == "--env-file" || a.starts_with("--env-file="));
    let env_file = flag(args, "--env-file").filter(|p| !p.is_empty());
    if asked && env_file.is_none() {
        eprintln!("openslot google-auth: --env-file needs a file name\n\n{USAGE}");
        return ExitCode::from(2);
    }
    let env_file = env_file.map(PathBuf::from);
    // Said now, before anyone signs in, rather than after.
    if let Some(path) = env_file.as_deref().filter(|p| p.exists()) {
        eprintln!(
            "openslot google-auth: {} already exists; it is not overwritten. Choose a new file name.",
            path.display()
        );
        return ExitCode::from(2);
    }
    match flow(&id, &secret, env_file.as_deref()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("openslot google-auth: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn flow(id: &str, secret: &str, env_file: Option<&Path>) -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("cannot listen on 127.0.0.1: {e}"))?;
    let redirect = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().map_err(|e| e.to_string())?.port()
    );
    let verifier = b64url(&random_bytes::<48>()?);
    let state = b64url(&random_bytes::<16>()?);
    let url = reqwest::Url::parse_with_params(
        AUTH_URL,
        &[
            ("client_id", id),
            ("redirect_uri", redirect.as_str()),
            ("response_type", "code"),
            ("scope", SCOPES),
            ("access_type", "offline"),
            ("prompt", "consent"),
            ("state", state.as_str()),
            ("code_challenge", challenge(&verifier).as_str()),
            ("code_challenge_method", "S256"),
        ],
    )
    .map_err(|e| format!("cannot build the address: {e}"))?;
    println!(
        "Open this address in your browser, sign in with the Google account whose calendar should hold the calls, and press Allow."
    );
    println!(
        "Tick every box Google shows: the calendar events one and the free/busy one.\n\n{url}\n"
    );
    println!("Waiting for Google to send you back (5 minutes)...");

    let code = tokio::time::timeout(Duration::from_secs(300), wait_for_code(&listener, &state))
        .await
        .map_err(|_| "timed out waiting for the browser".to_owned())??;

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.without_url().to_string())?;
    let res = http
        .post(crate::gcal::TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", id),
            ("client_secret", secret),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("could not reach Google: {}", e.without_url()))?;
    let status = res.status();
    let bytes = res
        .bytes()
        .await
        .map_err(|_| "Google's reply was not readable".to_owned())?;
    let body: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "Google's reply was not readable".to_owned())?;
    if !status.is_success() {
        let why = body["error_description"]
            .as_str()
            .or(body["error"].as_str())
            .unwrap_or("no reason given");
        return Err(format!(
            "Google refused the code (http {}): {why}",
            status.as_u16()
        ));
    }
    let refresh = body["refresh_token"].as_str().filter(|t| !t.is_empty()).ok_or("Google returned no refresh token. Run this again and press Allow on the consent screen.")?;
    let granted = body["scope"].as_str().unwrap_or_default();
    if !granted.contains("calendar.freebusy") {
        eprintln!(
            "Note: the free/busy permission was not granted, so your busy times will not be hidden from the page. Run this again and tick every box to turn that on."
        );
    }
    if !granted.contains("calendar.events") {
        eprintln!(
            "Note: the calendar events permission was not granted, so bookings cannot be added to your calendar. Run this again and tick every box."
        );
    }
    if let Some(path) = env_file {
        write_env_file(path, id, secret, refresh)?;
        println!("Wrote {}", path.display());
        return Ok(());
    }
    println!("\nDone. Add these lines to your .env (keep them private):\n");
    println!("GOOGLE_CLIENT_ID={id}");
    println!("GOOGLE_CLIENT_SECRET={secret}");
    println!("GOOGLE_REFRESH_TOKEN={refresh}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_matches_known_values() {
        assert_eq!(b64url(b""), "");
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn the_pkce_challenge_matches_rfc_7636() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn the_callback_is_read_only_when_it_carries_our_state() {
        let ok = read_callback("GET /?state=abc&code=4%2F0AbC-d HTTP/1.1", "abc")
            .unwrap()
            .unwrap();
        assert_eq!(ok, "4/0AbC-d");
        assert!(read_callback("GET /?state=other&code=x HTTP/1.1", "abc").is_none());
        assert!(read_callback("GET /favicon.ico HTTP/1.1", "abc").is_none());
        assert!(read_callback("POST / HTTP/1.1", "abc").is_none());
        let denied = read_callback("GET /?state=abc&error=access_denied HTTP/1.1", "abc")
            .unwrap()
            .unwrap_err();
        assert!(denied.contains("access_denied"));
    }

    #[test]
    fn the_env_file_is_new_private_and_never_overwritten() {
        let dir = crate::testutil::TempDir::new("envfile");
        let path = dir.path().join("google.env");
        write_env_file(&path, "an-id", "a-secret", "a-refresh-token").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "GOOGLE_CLIENT_ID=an-id\nGOOGLE_CLIENT_SECRET=a-secret\nGOOGLE_REFRESH_TOKEN=a-refresh-token\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        // a second run into the same name is refused and the first file is untouched
        let err = write_env_file(&path, "other", "other", "other").unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert!(!err.contains("other"), "{err}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("GOOGLE_REFRESH_TOKEN=a-refresh-token")
        );
        // a folder that is not there is an error that names the path, and nothing is created
        let missing = dir.path().join("nope").join("google.env");
        let err = write_env_file(&missing, "a", "b", "c").unwrap_err();
        assert!(err.starts_with("cannot create"), "{err}");
        assert!(!missing.exists());
    }

    #[test]
    fn the_env_file_flag_is_read_from_the_command_line_only() {
        let a: Vec<String> = ["--client-id", "one", "--env-file", "out.env"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(flag(&a, "--env-file").as_deref(), Some("out.env"));
        let a: Vec<String> = ["--env-file=out.env"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(flag(&a, "--env-file").as_deref(), Some("out.env"));
        assert_eq!(flag(&[], "--env-file"), None);
        assert_eq!(flag(&["--env-file".to_owned()], "--env-file"), None);
    }

    #[test]
    fn arguments_come_from_the_command_line_or_the_environment() {
        let a: Vec<String> = ["--client-id", "one", "--client-secret=two"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            arg(&a, "--client-id", "OPENSLOT_TEST_UNSET_1").as_deref(),
            Some("one")
        );
        assert_eq!(
            arg(&a, "--client-secret", "OPENSLOT_TEST_UNSET_2").as_deref(),
            Some("two")
        );
        assert_eq!(arg(&[], "--client-id", "OPENSLOT_TEST_UNSET_3"), None);
    }
}
