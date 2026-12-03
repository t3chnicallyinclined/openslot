//! The video link for a call that Google is not making.
//!
//! `MEET_URL` is either one standing link, or, with `{room}` in it, a pattern: every call then gets a room
//! of its own with a name nobody can guess. With `MEET_JWT_SECRET` each link also carries a signed pass
//! for that one room, in the form Jitsi Meet checks: one pass for the visitor and one for the host, who
//! alone is marked as moderator. A pass stops working a little after the call was due to end.

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::auth::b64url;

/// The marker in `MEET_URL` that is replaced by the call's own room name.
pub const ROOM: &str = "{room}";

/// How long after the end of the call a pass still opens the room.
const GRACE: Duration = Duration::hours(2);

/// How passes are signed (HS256) and what they claim, as the video server expects.
#[derive(Clone, PartialEq, Eq)]
pub struct Jwt {
    pub secret: String,
    /// `iss`: the app id the video server was given.
    pub issuer: String,
    /// `aud`.
    pub audience: String,
    /// `sub`: the video server's domain, or `*`.
    pub subject: String,
}

impl std::fmt::Debug for Jwt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jwt")
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meet {
    /// Empty: there is no link to give.
    pub url: String,
    pub jwt: Option<Jwt>,
}

/// The links for one call.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Links {
    /// What the visitor is sent.
    pub visitor: String,
    /// The host's own way in, when it differs from the visitor's; else empty.
    pub host: String,
}

/// RFC 2104 with SHA-256.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(Sha256::digest(key).as_ref());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    let mut out = [0u8; 32];
    out.copy_from_slice(outer.finalize().as_ref());
    out
}

/// 80 random bits as hex: a room name nobody can guess, in the lower case video servers expect.
fn new_room() -> Result<String, getrandom::Error> {
    let mut b = [0u8; 10];
    getrandom::fill(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl Jwt {
    /// A pass for `room` that ends at `expires` (Unix seconds). Only a moderator's pass carries a name:
    /// nothing the visitor typed goes into a link.
    fn pass(&self, room: &str, expires: i64, moderator: bool, name: &str) -> String {
        let mut user = json!({ "moderator": moderator });
        if !name.is_empty() {
            user["name"] = json!(name);
        }
        let claims = json!({
            "aud": self.audience,
            "iss": self.issuer,
            "sub": self.subject,
            "room": room,
            "exp": expires,
            "context": { "user": user },
        });
        let signed = format!(
            "{}.{}",
            b64url(br#"{"alg":"HS256","typ":"JWT"}"#),
            b64url(claims.to_string().as_bytes())
        );
        let signature = hmac_sha256(self.secret.as_bytes(), signed.as_bytes());
        format!("{signed}.{}", b64url(&signature))
    }
}

impl Meet {
    /// Every call gets its own room.
    pub fn per_call(&self) -> bool {
        self.url.contains(ROOM)
    }

    /// The links for a call that ends at `ends`. `host` is the name on the host's pass.
    pub fn links(&self, ends: DateTime<Utc>, host: &str) -> Result<Links, getrandom::Error> {
        if !self.per_call() {
            return Ok(Links {
                visitor: self.url.clone(),
                host: String::new(),
            });
        }
        let random = new_room()?;
        let address = self.url.replace(ROOM, &random);
        let Some(jwt) = &self.jwt else {
            return Ok(Links {
                visitor: address,
                host: String::new(),
            });
        };
        // The room the video server sees is the whole piece of the path, in lower case: with
        // `/acme-{room}` it is `acme-<random>`, and that is what the pass must name.
        let (before, after) = self.url.split_once(ROOM).unwrap_or((&self.url, ""));
        let room = format!(
            "{}{random}{}",
            before.rsplit('/').next().unwrap_or_default(),
            after.split(['/', '?', '#']).next().unwrap_or_default()
        )
        .to_lowercase();
        let expires = (ends + GRACE).timestamp();
        // the pass goes in the query, before any `#` part
        let (page, fragment) = match address.split_once('#') {
            Some((page, fragment)) => (page, format!("#{fragment}")),
            None => (address.as_str(), String::new()),
        };
        let join = if page.contains('?') { '&' } else { '?' };
        let with = |pass: String| format!("{page}{join}jwt={pass}{fragment}");
        Ok(Links {
            visitor: with(jwt.pass(&room, expires, false, "")),
            host: with(jwt.pass(&room, expires, true, host)),
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Standard base64url, without padding, back to bytes.
    pub fn unb64url(s: &str) -> Vec<u8> {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0);
        for c in s.bytes() {
            let v = T.iter().position(|t| *t == c).expect("base64url") as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }

    /// The claims of the pass in `link`, after checking its signature with `secret`.
    pub fn claims(link: &str, secret: &str) -> serde_json::Value {
        let pass = link.split("jwt=").nth(1).expect("a pass in the link");
        let parts: Vec<&str> = pass.split('.').collect();
        assert_eq!(parts.len(), 3, "{pass}");
        assert_eq!(
            unb64url(parts[0]),
            br#"{"alg":"HS256","typ":"JWT"}"#.to_vec()
        );
        let signed = format!("{}.{}", parts[0], parts[1]);
        assert_eq!(
            unb64url(parts[2]),
            hmac_sha256(secret.as_bytes(), signed.as_bytes()).to_vec(),
            "signature"
        );
        serde_json::from_slice(&unb64url(parts[1])).unwrap()
    }

    fn jitsi() -> Meet {
        Meet {
            url: "https://meet.example.com/{room}".into(),
            jwt: Some(Jwt {
                secret: "an-example-signing-key".into(),
                issuer: "acme".into(),
                audience: "jitsi".into(),
                subject: "*".into(),
            }),
        }
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // a key longer than one block is hashed first
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn a_standing_link_is_the_same_for_every_call() {
        let meet = Meet {
            url: "https://meet.example.com/abc".into(),
            jwt: None,
        };
        let links = meet.links(Utc::now(), "Sam").unwrap();
        assert_eq!(links.visitor, "https://meet.example.com/abc");
        assert!(links.host.is_empty());
        assert_eq!(
            Meet::default().links(Utc::now(), "Sam").unwrap(),
            Links::default()
        );
    }

    #[test]
    fn a_pattern_gives_every_call_its_own_room() {
        let meet = Meet {
            url: "https://meet.example.com/acme-{room}".into(),
            jwt: None,
        };
        let (a, b) = (
            meet.links(Utc::now(), "Sam").unwrap(),
            meet.links(Utc::now(), "Sam").unwrap(),
        );
        assert_ne!(a.visitor, b.visitor);
        assert!(a.host.is_empty(), "one link for both sides without passes");
        let room = a
            .visitor
            .strip_prefix("https://meet.example.com/acme-")
            .unwrap();
        assert!(
            room.len() == 20
                && room
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "{room}"
        );
    }

    #[test]
    fn each_side_gets_a_pass_for_that_room_only_and_only_the_host_moderates() {
        let ends = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let links = jitsi().links(ends, "Sam at Acme").unwrap();
        let (visitor, host) = (
            claims(&links.visitor, "an-example-signing-key"),
            claims(&links.host, "an-example-signing-key"),
        );
        let room = links
            .visitor
            .strip_prefix("https://meet.example.com/")
            .and_then(|r| r.split('?').next())
            .unwrap();
        assert!(
            links
                .host
                .starts_with(&format!("https://meet.example.com/{room}?jwt="))
        );
        for c in [&visitor, &host] {
            assert_eq!(c["room"], json!(room));
            assert_eq!(
                (&c["aud"], &c["iss"], &c["sub"]),
                (&json!("jitsi"), &json!("acme"), &json!("*"))
            );
            // two hours after the call was due to end
            assert_eq!(c["exp"], json!(1_800_000_000i64 + 7200));
        }
        assert_eq!(visitor["context"]["user"], json!({"moderator": false}));
        assert_eq!(
            host["context"]["user"],
            json!({"moderator": true, "name": "Sam at Acme"})
        );
        // a second call is a different room
        let other = jitsi().links(ends, "Sam at Acme").unwrap();
        assert_ne!(
            claims(&other.visitor, "an-example-signing-key")["room"],
            visitor["room"]
        );
    }

    #[test]
    fn a_pass_joins_an_address_that_already_has_a_query() {
        let mut meet = jitsi();
        meet.url = "https://meet.example.com/{room}?lang=en".into();
        let links = meet.links(Utc::now(), "Sam").unwrap();
        assert!(links.visitor.contains("?lang=en&jwt="), "{}", links.visitor);
    }

    #[test]
    fn a_pass_goes_before_a_hash_part_and_names_the_whole_room() {
        let mut meet = jitsi();
        meet.url =
            "https://meet.example.com/rooms/Acme-{room}-call#config.startWithAudioMuted=true"
                .into();
        let links = meet.links(Utc::now(), "Sam").unwrap();
        let (page, fragment) = links.visitor.split_once('#').unwrap();
        assert_eq!(fragment, "config.startWithAudioMuted=true");
        let (path, pass) = page.split_once("?jwt=").unwrap();
        assert!(!pass.contains(['?', '#', '&']), "{pass}");
        let room = path
            .strip_prefix("https://meet.example.com/rooms/")
            .unwrap();
        assert!(
            room.starts_with("Acme-") && room.ends_with("-call"),
            "{room}"
        );
        // what the pass names is the room as the server sees it: the whole piece, in lower case
        assert_eq!(
            claims(page, "an-example-signing-key")["room"],
            json!(room.to_lowercase())
        );
    }

    #[test]
    fn the_signing_key_is_not_printed() {
        assert!(!format!("{:?}", jitsi()).contains("an-example-signing-key"));
    }
}
