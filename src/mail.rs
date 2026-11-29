//! Outgoing email over SMTP, and the calendar-invite wrapper around a message.

use std::time::Duration;

use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::config::Smtp;

pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    pub from: Mailbox,
    pub to: Mailbox,
}

impl Mailer {
    pub fn new(cfg: &Smtp) -> Result<Self, String> {
        // 465 is implicit TLS, 587 requires STARTTLS; any other port (25, 2525, a local relay) upgrades
        // to TLS when the server offers it.
        let builder = match cfg.port {
            465 => AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host)
                .map_err(|e| format!("SMTP_HOST: {e}"))?,
            587 => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.host)
                .map_err(|e| format!("SMTP_HOST: {e}"))?,
            _ => {
                let params =
                    TlsParameters::new(cfg.host.clone()).map_err(|e| format!("SMTP_HOST: {e}"))?;
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.host)
                    .tls(Tls::Opportunistic(params))
            }
        };
        let builder = match &cfg.auth {
            Some((user, pass)) => builder.credentials(Credentials::new(user.clone(), pass.clone())),
            None => builder,
        };
        let transport = builder
            .port(cfg.port)
            .timeout(Some(Duration::from_secs(20)))
            .build();
        Ok(Self {
            transport,
            from: cfg.from.clone(),
            to: cfg.to.clone(),
        })
    }

    pub async fn send(&self, message: Message) -> Result<(), String> {
        // lettre's error text carries the server's reply, never the credentials.
        self.transport
            .send(message)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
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
}
