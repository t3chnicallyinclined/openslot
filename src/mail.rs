//! Outgoing email over SMTP, and the calendar-invite wrapper around a message.

use std::time::Duration;

use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::config::{Config, Smtp};

/// The longest one message may take to hand over, start to finish.
const SEND_PATIENCE: Duration = Duration::from_secs(15);

pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    /// The server's own address (`MAIL_FROM`).
    from: Mailbox,
    /// The owner (`MAIL_TO`).
    to: Mailbox,
    /// The visitor's mail comes from the business, by name, and answers go to the host.
    business: String,
    host: String,
}

/// How the connection to the SMTP server is protected.
#[derive(Debug, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte (port 465).
    Implicit,
    /// STARTTLS, and the connection fails if the server does not offer it.
    Required,
    /// TLS if the server offers it; only without a login, e.g. a local relay.
    Opportunistic,
}

/// With a login (`SMTP_USER`) TLS is always required, on every port, so the password never travels in
/// the clear. Without a login: 465 is implicit TLS, 587 requires STARTTLS, other ports are opportunistic.
pub fn security(port: u16, has_login: bool) -> Security {
    match (port, has_login) {
        (465, _) => Security::Implicit,
        (587, _) | (_, true) => Security::Required,
        _ => Security::Opportunistic,
    }
}

/// What went wrong with a send, in words that cannot carry an address or a server's reply text.
pub fn error_class(e: &lettre::transport::smtp::Error) -> String {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_tls() {
        "tls"
    } else if e.is_permanent() {
        "permanent"
    } else if e.is_transient() {
        "transient"
    } else if e.is_client() {
        "client"
    } else if e.is_response() {
        "response"
    } else {
        "other"
    };
    match e.status() {
        Some(code) => format!("smtp {kind} {code}"),
        None => format!("smtp {kind}"),
    }
}

impl Mailer {
    pub fn new(cfg: &Smtp, site: &Config) -> Result<Self, String> {
        let host_err = |e: lettre::transport::smtp::Error| format!("SMTP_HOST: {e}");
        let builder = match security(cfg.port, cfg.auth.is_some()) {
            Security::Implicit => {
                AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host).map_err(host_err)?
            }
            Security::Required => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.host).map_err(host_err)?
            }
            Security::Opportunistic => {
                let params = TlsParameters::new(cfg.host.clone()).map_err(host_err)?;
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.host)
                    .tls(Tls::Opportunistic(params))
            }
        };
        let builder = match &cfg.auth {
            Some((user, pass)) => builder.credentials(Credentials::new(user.clone(), pass.clone())),
            None => builder,
        };
        // Mail servers expect a real name in the greeting, not the library's placeholder.
        let hello = match site.domain.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => ClientId::Ipv4(ip),
            Ok(std::net::IpAddr::V6(ip)) => ClientId::Ipv6(ip),
            Err(_) => ClientId::Domain(site.domain.clone()),
        };
        let transport = builder
            .port(cfg.port)
            .hello_name(hello)
            .timeout(Some(Duration::from_secs(10)))
            .build();
        Ok(Self {
            transport,
            from: cfg.from.clone(),
            to: cfg.to.clone(),
            business: site.business.clone(),
            host: site.host_label().to_owned(),
        })
    }

    /// The server's own address, as text.
    pub fn sender(&self) -> String {
        self.from.email.to_string()
    }

    /// The owner's address, as text.
    pub fn owner(&self) -> String {
        self.to.email.to_string()
    }

    /// Mails the owner. A reply goes to the visitor (name, which may be empty, and address).
    pub async fn tell_owner(
        &self,
        visitor: Option<(&str, &str)>,
        subject: String,
        body: MultiPart,
    ) -> Result<(), String> {
        let mut mail = Message::builder()
            .from(self.from.clone())
            .to(self.to.clone())
            .subject(subject);
        if let Some((name, email)) = visitor
            && let Ok(address) = email.parse::<Address>()
        {
            let name = Some(name.to_owned()).filter(|n| !n.is_empty());
            mail = mail.reply_to(Mailbox::new(name, address));
        }
        self.send(mail.multipart(body)).await
    }

    /// Mails the visitor, from the business by name. A reply goes to the owner.
    pub async fn tell_visitor(
        &self,
        email: &str,
        subject: String,
        body: MultiPart,
    ) -> Result<(), String> {
        let to = email.parse::<Address>().map_err(|_| "address")?;
        let mail = Message::builder()
            .from(Mailbox::new(
                Some(self.business.clone()),
                self.from.email.clone(),
            ))
            .to(Mailbox::new(None, to))
            .reply_to(Mailbox::new(Some(self.host.clone()), self.to.email.clone()))
            .subject(subject)
            .multipart(body);
        self.send(mail).await
    }

    /// The error is a class and status code only: lettre's own text can repeat the recipient's address.
    async fn send(&self, mail: Result<Message, lettre::error::Error>) -> Result<(), String> {
        let mail = mail.map_err(|_| "message could not be built")?;
        match tokio::time::timeout(SEND_PATIENCE, self.transport.send(mail)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(error_class(&e)),
            Err(_) => Err("smtp timeout".to_owned()),
        }
    }
}

/// An email a mail program treats as a calendar invitation: the text, the same event as a
/// `text/calendar` alternative (this is what Gmail, Outlook and Apple Mail act on), and the file attached
/// for programs that only look at attachments.
pub fn invitation(text: String, ics: String, method: &str) -> MultiPart {
    let inline = ContentType::parse(&format!("text/calendar; charset=utf-8; method={method}"))
        .unwrap_or(ContentType::TEXT_PLAIN);
    let file = ContentType::parse("application/ics").unwrap_or(ContentType::TEXT_PLAIN);
    MultiPart::mixed()
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(text))
                .singlepart(SinglePart::builder().header(inline).body(ics.clone())),
        )
        .singlepart(Attachment::new("invite.ics".to_owned()).body(ics, file))
}

/// Plain text with no invite.
pub fn plain(text: String) -> MultiPart {
    MultiPart::mixed().singlepart(SinglePart::plain(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_mail_carries_the_event_inline_and_as_a_file() {
        let ics = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nEND:VCALENDAR\r\n".to_owned();
        let mail = Message::builder()
            .from("a@b.co".parse().unwrap())
            .to("c@d.co".parse().unwrap())
            .subject("s")
            .multipart(invitation("hello".to_owned(), ics, "REQUEST"))
            .unwrap();
        let raw = String::from_utf8(mail.formatted()).unwrap();
        assert!(
            raw.contains("multipart/mixed") && raw.contains("multipart/alternative"),
            "{raw}"
        );
        assert!(
            raw.contains("text/calendar; charset=utf-8; method=REQUEST"),
            "{raw}"
        );
        assert!(
            raw.contains("invite.ics") && raw.contains("METHOD:REQUEST"),
            "{raw}"
        );
        // the text comes before the calendar part, so a program that shows only one shows the words
        assert!(raw.find("hello").unwrap() < raw.find("text/calendar").unwrap());
    }

    #[test]
    fn a_header_injection_attempt_in_a_name_cannot_add_a_header() {
        let evil = "Ada\r\nBcc: x@y.z";
        let m = Message::builder()
            .from("a@b.co".parse().unwrap())
            .to(Mailbox::new(
                Some(evil.to_owned()),
                "c@d.co".parse().unwrap(),
            ))
            .subject(format!("Booked: {evil}"))
            .multipart(plain("x".to_owned()))
            .unwrap();
        let raw = String::from_utf8(m.formatted()).unwrap();
        assert!(!raw.contains("\r\nBcc:"), "{raw}");
    }

    #[test]
    fn a_login_always_means_tls() {
        assert_eq!(security(465, true), Security::Implicit);
        assert_eq!(security(465, false), Security::Implicit);
        assert_eq!(security(587, true), Security::Required);
        assert_eq!(security(587, false), Security::Required);
        // the cases that used to be plaintext-capable
        assert_eq!(security(25, true), Security::Required);
        assert_eq!(security(2525, true), Security::Required);
        // opportunistic only without credentials
        assert_eq!(security(25, false), Security::Opportunistic);
        assert_eq!(security(1025, false), Security::Opportunistic);
    }
}
