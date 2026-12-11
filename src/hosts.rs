//! The people a booking link can name: the `HOSTS_FILE` list, and the photos in `PHOTOS_DIR`.
//!
//! A booking link ending in `?host=<key>` shows that person's card above the calendar, and the booking
//! carries the key. Everything in a card is public. The one private thing is the optional email address,
//! which only the calendar invite uses and no page or API answer ever shows.

use std::path::Path;

use serde_json::{Value, json};

use crate::booking::plausible_email;

/// The largest photo that is checked at start and served.
pub const MAX_PHOTO_BYTES: u64 = 2 * 1024 * 1024;
/// The largest hosts file read at start.
const MAX_FILE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub key: String,
    pub name: String,
    pub title: Option<String>,
    pub intro: Option<String>,
    /// A file name inside `PHOTOS_DIR`.
    pub photo: Option<String>,
    /// Added as a guest to the Google Calendar event. Never shown.
    pub email: Option<String>,
}

#[derive(Debug, Default)]
pub struct Hosts(Vec<Host>);

impl Hosts {
    pub fn get(&self, key: &str) -> Option<&Host> {
        self.0.iter().find(|h| h.key == key)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Host> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// 1 to 40 of `a-z`, `0-9` and `-`.
pub fn valid_key(s: &str) -> bool {
    (1..=40).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The content type of a photo file name of the allowed shape (`<key>.jpg`, `.jpeg`, `.png` or
/// `.webp`), or `None` for any other name.
pub fn photo_type(name: &str) -> Option<&'static str> {
    let (stem, ext) = name.rsplit_once('.')?;
    if !valid_key(stem) {
        return None;
    }
    match ext {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

impl Host {
    /// Where the photo can be fetched from, as a full address.
    pub fn photo_url(&self, public_url: &str) -> Option<String> {
        self.photo
            .as_ref()
            .map(|p| format!("{public_url}/photos/{p}"))
    }

    /// What `GET /api/hosts/<key>` answers: the card, and no email address.
    pub fn card(&self, public_url: &str) -> Value {
        json!({
            "key": self.key,
            "name": self.name,
            "title": self.title,
            "intro": self.intro,
            "photo_url": self.photo_url(public_url),
        })
    }
}

/// One entry of the list. The error says what is wrong with it, never what it holds.
fn entry(value: &Value) -> Result<Host, String> {
    let Value::Object(fields) = value else {
        return Err(
            "must be an object like {\"key\": \"alex\", \"name\": \"Alex Example\"}".into(),
        );
    };
    // A missing, null or blank value is "not given"; a value that is not text, or is too long, is wrong.
    let text = |field: &str, max: usize| -> Result<Option<String>, String> {
        match fields.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                let s = s.trim();
                if s.chars().any(char::is_control) {
                    Err(format!("{field} must be one line"))
                } else if s.chars().count() > max {
                    Err(format!("{field} is longer than {max} characters"))
                } else {
                    Ok(Some(s.to_owned()).filter(|s| !s.is_empty()))
                }
            }
            Some(_) => Err(format!("{field} must be text")),
        }
    };
    let key = text("key", 100)?.ok_or("key is missing")?;
    if !valid_key(&key) {
        return Err(
            "key must be 1 to 40 characters, only a-z, 0-9 and - (no capitals or spaces)".into(),
        );
    }
    let name = text("name", 80)?.ok_or("name is missing")?;
    let title = text("title", 80)?;
    let intro = text("intro", 280)?;
    let photo = text("photo", 100)?;
    if let Some(p) = &photo
        && photo_type(p).is_none()
    {
        return Err(
            "photo must be a file name like alex.jpg: a-z, 0-9 and -, then .jpg, .jpeg, .png or .webp"
                .into(),
        );
    }
    let email = text("email", 200)?;
    if let Some(e) = &email
        && !plausible_email(e)
    {
        return Err("email is not an email address".into());
    }
    Ok(Host {
        key,
        name,
        title,
        intro,
        photo,
        email,
    })
}

/// Reads the text of a hosts file. Errors name the entry (its place in the list, and its key when it
/// has a usable one) and never repeat the file.
pub fn parse(text: &str) -> Result<Hosts, String> {
    let list: Value = serde_json::from_str(text).map_err(|e| format!("is not valid JSON ({e})"))?;
    let Value::Array(items) = list else {
        return Err(
            "must be a JSON list of hosts, like [{\"key\": \"alex\", \"name\": \"Alex Example\"}]"
                .into(),
        );
    };
    let mut hosts: Vec<Host> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let at = i + 1;
        let who = match item.get("key").and_then(Value::as_str) {
            Some(k) if valid_key(k) => format!("host {at} (\"{k}\")"),
            _ => format!("host {at}"),
        };
        let host = entry(item).map_err(|e| format!("{who}: {e}"))?;
        if let Some(first) = hosts.iter().position(|h| h.key == host.key) {
            return Err(format!(
                "{who}: the key is already used by host {}",
                first + 1
            ));
        }
        hosts.push(host);
    }
    Ok(Hosts(hosts))
}

/// A photo that is where its host says it is: a regular file in `dir`, no bigger than the limit.
fn check_photo(dir: Option<&Path>, name: &str) -> Result<(), String> {
    let Some(dir) = dir else {
        return Err(format!("photo \"{name}\" needs PHOTOS_DIR to be set"));
    };
    match std::fs::metadata(dir.join(name)) {
        Ok(m) if m.is_file() && m.len() <= MAX_PHOTO_BYTES => Ok(()),
        Ok(m) if m.is_file() => Err(format!("photo \"{name}\" is bigger than 2 MB")),
        _ => Err(format!("photo \"{name}\" is not in PHOTOS_DIR")),
    }
}

/// Reads `path` and checks every photo it names against `photos`.
pub fn load(path: &Path, photos: Option<&Path>) -> Result<Hosts, String> {
    let bytes = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .len();
    if bytes > MAX_FILE_BYTES {
        return Err(format!("{} is too big for a hosts file", path.display()));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let hosts = parse(&text)?;
    for (i, h) in hosts.iter().enumerate() {
        if let Some(p) = &h.photo {
            check_photo(photos, p).map_err(|e| format!("host {} (\"{}\"): {e}", i + 1, h.key))?;
        }
    }
    Ok(hosts)
}

/// Text that is safe inside HTML, in a tag or in an attribute value.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// The words a visitor and a link preview see for this host: "Book a call with Alex Example".
pub fn page_title(host: &Host) -> String {
    format!("Book a call with {}", host.name)
}

/// The booking page with this host's title and a link preview (name, intro, photo) in its head, for
/// people who are sent the link and for programs that read the page without running it.
pub fn page(index_html: &str, host: &Host, public_url: &str) -> String {
    let title = escape_html(&page_title(host));
    let about = host
        .intro
        .as_deref()
        .or(host.title.as_deref())
        .unwrap_or("Pick a time that suits you.");
    let mut head = format!(
        "<title>{title}</title>\n<meta property=\"og:type\" content=\"website\">\n\
         <meta property=\"og:title\" content=\"{title}\">\n\
         <meta property=\"og:description\" content=\"{}\">",
        escape_html(about)
    );
    if let Some(url) = host.photo_url(public_url) {
        head += &format!(
            "\n<meta property=\"og:image\" content=\"{}\">",
            escape_html(&url)
        );
    }
    index_html.replacen("<title>Book a time</title>", &head, 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn bad(text: &str) -> String {
        match parse(text) {
            Err(e) => e,
            Ok(_) => panic!("expected an error for {text}"),
        }
    }

    #[test]
    fn a_good_file_is_read_with_every_field() {
        let hosts = parse(
            r#"[{"key":"alex","name":"Alex Example","title":"Growth lead","intro":"Happy to talk.",
                 "photo":"alex.jpg","email":"alex@example.com"},
                {"key":"sam-2","name":"Sam Sample"}]"#,
        )
        .unwrap();
        assert_eq!(hosts.len(), 2);
        let alex = hosts.get("alex").unwrap();
        assert_eq!(
            (
                alex.name.as_str(),
                alex.title.as_deref(),
                alex.intro.as_deref()
            ),
            ("Alex Example", Some("Growth lead"), Some("Happy to talk."))
        );
        assert_eq!(
            (alex.photo.as_deref(), alex.email.as_deref()),
            (Some("alex.jpg"), Some("alex@example.com"))
        );
        // only the name and key are needed; blank and null fields count as left out
        let sam = hosts.get("sam-2").unwrap();
        assert_eq!(
            (&sam.title, &sam.intro, &sam.photo, &sam.email),
            (&None, &None, &None, &None)
        );
        let blank =
            parse(r#"[{"key":"a","name":"A","title":"  ","intro":null,"email":""}]"#).unwrap();
        assert!(blank.get("a").unwrap().title.is_none() && blank.get("a").unwrap().intro.is_none());
        assert!(hosts.get("nobody").is_none());
        // a list with nothing in it is fine, and other fields are left alone
        assert_eq!(parse("[]").unwrap().len(), 0);
        assert!(parse(r#"[{"key":"a","name":"A","role":"x"}]"#).is_ok());
    }

    #[test]
    fn a_bad_entry_is_named_and_the_file_is_not_repeated() {
        let long_intro = format!(
            r#"[{{"key":"a","name":"A","intro":"{}"}}]"#,
            "x".repeat(281)
        );
        let long_key = format!(r#"[{{"key":"{}","name":"A"}}]"#, "k".repeat(41));
        let cases: Vec<(&str, &str)> = vec![
            (
                r#"[{"key":"alex","name":"A"},{"key":"bob"}]"#,
                "host 2 (\"bob\"): name is missing",
            ),
            (r#"[{"name":"A"}]"#, "host 1: key is missing"),
            (r#"[{"key":"Alex","name":"A"}]"#, "host 1: key must be"),
            (r#"[{"key":"a b","name":"A"}]"#, "host 1: key must be"),
            (r#"[{"key":"a/../b","name":"A"}]"#, "host 1: key must be"),
            (r#"[{"key":"","name":"A"}]"#, "host 1: key is missing"),
            (long_key.as_str(), "host 1: key must be"),
            (
                r#"[{"key":"a","name":"A"},{"key":"b","name":"B"},{"key":"a","name":"C"}]"#,
                "host 3 (\"a\"): the key is already used by host 1",
            ),
            (
                r#"[{"key":"a","name":"   "}]"#,
                "host 1 (\"a\"): name is missing",
            ),
            (r#"[{"key":"a","name":"A\nB"}]"#, "name must be one line"),
            (r#"[{"key":"a","name":5}]"#, "name must be text"),
            (long_intro.as_str(), "intro is longer than 280 characters"),
            (
                r#"[{"key":"a","name":"A","photo":"../a.jpg"}]"#,
                "photo must be a file name",
            ),
            (
                r#"[{"key":"a","name":"A","photo":"A.JPG"}]"#,
                "photo must be a file name",
            ),
            (
                r#"[{"key":"a","name":"A","photo":"a.gif"}]"#,
                "photo must be a file name",
            ),
            (
                r#"[{"key":"a","name":"A","email":"not an email"}]"#,
                "email is not an email address",
            ),
            (r#"{"key":"a"}"#, "must be a JSON list"),
            (r#"["alex"]"#, "host 1: must be an object"),
        ];
        for (text, expect) in cases {
            let e = bad(text);
            assert!(e.contains(expect), "{text} gave {e}");
        }
        assert!(bad("not json").starts_with("is not valid JSON"));
        // the message says what is wrong, never what the file holds
        let e = bad(r#"[{"key":"a","name":"Secret Person","title":5}]"#);
        assert!(
            e.contains("title must be text") && !e.contains("Secret"),
            "{e}"
        );
    }

    #[test]
    fn photo_names_follow_one_rule() {
        for (name, kind) in [
            ("alex.jpg", "image/jpeg"),
            ("alex.jpeg", "image/jpeg"),
            ("a-1.png", "image/png"),
            ("x.webp", "image/webp"),
        ] {
            assert_eq!(photo_type(name), Some(kind), "{name}");
        }
        let forty = format!("{}.jpg", "a".repeat(40));
        assert!(photo_type(&forty).is_some());
        let forty_one = format!("{}.jpg", "a".repeat(41));
        for bad in [
            "",
            ".jpg",
            "alex",
            "Alex.jpg",
            "alex.JPG",
            "alex.gif",
            "alex.svg",
            "a.b.jpg",
            "../alex.jpg",
            "..%2falex.jpg",
            "sub/alex.jpg",
            "sub\\alex.jpg",
            "alex.jpg ",
            "al ex.jpg",
            "alex.jpg.exe",
            "alex_1.jpg",
            forty_one.as_str(),
        ] {
            assert_eq!(photo_type(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_file_on_disk_is_checked_with_its_photos() {
        let dir = TempDir::new("hosts-file");
        let list = dir.path().join("hosts.json");
        let write = |text: &str| std::fs::write(&list, text).unwrap();
        write(r#"[{"key":"alex","name":"Alex","photo":"alex.jpg"}]"#);
        // no folder given
        let e = load(&list, None).unwrap_err();
        assert!(
            e.contains("host 1 (\"alex\")") && e.contains("needs PHOTOS_DIR"),
            "{e}"
        );
        // the folder has no such file
        let e = load(&list, Some(dir.path())).unwrap_err();
        assert!(e.contains("\"alex.jpg\" is not in PHOTOS_DIR"), "{e}");
        // a folder where the file should be is not a photo
        std::fs::create_dir(dir.path().join("alex.jpg")).unwrap();
        assert!(load(&list, Some(dir.path())).is_err());
        std::fs::remove_dir(dir.path().join("alex.jpg")).unwrap();
        // too big
        let big = std::fs::File::create(dir.path().join("alex.jpg")).unwrap();
        big.set_len(MAX_PHOTO_BYTES + 1).unwrap();
        drop(big);
        let e = load(&list, Some(dir.path())).unwrap_err();
        assert!(e.contains("bigger than 2 MB"), "{e}");
        // fine
        std::fs::write(dir.path().join("alex.jpg"), b"x").unwrap();
        assert_eq!(load(&list, Some(dir.path())).unwrap().len(), 1);
        // a file that is not there
        let e = load(&dir.path().join("none.json"), None).unwrap_err();
        assert!(e.starts_with("cannot read"), "{e}");
    }

    #[test]
    fn the_card_has_no_email_and_the_page_head_is_escaped() {
        let host = Host {
            key: "tom".into(),
            name: "Tom & \"Jerry\" <Co>".into(),
            title: Some("Lead".into()),
            intro: Some("It's <b>nice</b>".into()),
            photo: Some("tom.png".into()),
            email: Some("tom@example.com".into()),
        };
        let card = host.card("https://book.example.com");
        assert_eq!(
            card,
            json!({"key":"tom","name":"Tom & \"Jerry\" <Co>","title":"Lead","intro":"It's <b>nice</b>",
                   "photo_url":"https://book.example.com/photos/tom.png"})
        );
        assert!(!card.to_string().contains("tom@example.com"));
        let html = page(
            "<head>\n<title>Book a time</title>\n</head>",
            &host,
            "https://book.example.com",
        );
        assert!(
            html.contains("<title>Book a call with Tom &amp; &quot;Jerry&quot; &lt;Co&gt;</title>"),
            "{html}"
        );
        assert!(
            html.contains("content=\"It&#39;s &lt;b&gt;nice&lt;/b&gt;\""),
            "{html}"
        );
        assert!(html.contains("og:image\" content=\"https://book.example.com/photos/tom.png\""));
        assert!(!html.contains("<b>") && !html.contains("Book a time"));
        // with nothing else to say the preview still has words, and no image
        let plain = Host {
            title: None,
            intro: None,
            photo: None,
            ..host
        };
        let html = page("<title>Book a time</title>", &plain, "https://x.example");
        assert!(html.contains("Pick a time that suits you.") && !html.contains("og:image"));
        assert_eq!(plain.card("https://x.example")["photo_url"], Value::Null);
    }
}
