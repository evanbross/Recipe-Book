//! Sends plain-text email through one SMTP relay. Port of `zt_common.smtp` (from
//! `../infra/zt-common`): the same settings, one attempt per send, a verifying STARTTLS when
//! `use_tls` is on, and an error that names the relay and the reason but never the password.
//!
//! Locally the relay is ../infra's MailHog (`localhost:11025`); read what was sent at
//! http://mailhog.localhost. Nothing is delivered for real.

use std::fmt;
use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

/// Fail fast: a request handler is waiting on the send, and nothing here retries, so the
/// worst case is this timeout per network step, not a multiple of it.
const TIMEOUT: Duration = Duration::from_secs(10);

// ai: claude-sonnet-5-5 | 2026-12-18
/// Where and how to send. `use_tls` upgrades the connection with STARTTLS; an empty `user`
/// means the relay takes mail without logging in (MailHog).
#[derive(Clone, PartialEq, Eq)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    pub from_address: String,
    pub user: String,
    pub password: String,
    pub use_tls: bool,
}

impl fmt::Debug for SmtpSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SmtpSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("from_address", &self.from_address)
            .field("use_tls", &self.use_tls)
            .finish_non_exhaustive()
    }
}

impl SmtpSettings {
    /// The host is quoted with `{:?}` so stray whitespace in a saved setting shows up in an
    /// error instead of hiding in it.
    fn relay(&self) -> String {
        format!("{:?} port {}", self.host, self.port)
    }
}

/// Sending failed before the relay accepted the message, so a caller may retry safely.
#[derive(Debug)]
pub struct SmtpDeliveryError(pub String);

impl fmt::Display for SmtpDeliveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SmtpDeliveryError {}

// ai: claude-sonnet-5-5 | 2026-12-18
pub async fn send_email(settings: &SmtpSettings, to: &str, subject: &str, body_text: &str) -> Result<(), SmtpDeliveryError> {
    let failed = |reason: String| SmtpDeliveryError(format!("Could not send through the SMTP relay {}: {reason}", settings.relay()));

    let message = Message::builder()
        .from(settings.from_address.parse().map_err(|error| failed(format!("the From address is not valid ({error})")))?)
        .to(to.parse().map_err(|error| failed(format!("the To address is not valid ({error})")))?)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body_text.to_owned())
        .map_err(|error| failed(format!("the message could not be built ({error})")))?;

    // STARTTLS checks the relay's certificate against the system roots: a relay impersonated
    // on the network is caught before credentials and the message go out over it.
    let builder = if settings.use_tls {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&settings.host).map_err(|error| failed(describe_failure(&error)))?
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.host)
    };
    let builder = builder.port(settings.port).timeout(Some(TIMEOUT));
    let builder = if settings.user.is_empty() {
        builder
    } else {
        builder.credentials(Credentials::new(settings.user.clone(), settings.password.clone()))
    };

    match builder.build().send(message).await {
        Ok(_) => Ok(()),
        Err(error) => {
            tracing::error!("SMTP delivery to {to} through {} failed: {}", settings.relay(), describe_failure(&error));
            Err(failed(describe_failure(&error)))
        }
    }
}

/// A short reason an admin can act on, for the common failures. Never includes credentials:
/// lettre's errors carry the server's replies and the I/O cause, not what was sent.
fn describe_failure(error: &(dyn std::error::Error + 'static)) -> String {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                std::io::ErrorKind::ConnectionRefused => "nothing is accepting connections at that host and port".to_owned(),
                std::io::ErrorKind::TimedOut => "the connection timed out".to_owned(),
                _ => format!("the host could not be reached ({io})"),
            };
        }
        cause = current.source();
    }
    let text = error.to_string();
    if text.contains("535") || text.to_lowercase().contains("authentication") {
        return "the relay rejected the SMTP user name or password".to_owned();
    }
    if text.to_lowercase().contains("timed out") {
        return "the connection timed out".to_owned();
    }
    text
}

#[cfg(test)]
pub mod fake {
    //! A stand-in SMTP relay on a local port that records what it was sent.
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    pub type Inbox = Arc<Mutex<Vec<String>>>;

    /// Starts a relay that accepts every message (or answers `reject_with` to `DATA`, e.g.
    /// "550 no"); returns its port and what it received, one string per message.
    pub async fn relay(reject_with: Option<&'static str>) -> (u16, Inbox) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let inbox: Inbox = Arc::default();
        let stored = inbox.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let inbox = stored.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    write.write_all(b"220 fake ESMTP\r\n").await.ok();
                    let mut message = String::new();
                    let mut in_data = false;
                    while let Ok(Some(line)) = lines.next_line().await {
                        if in_data {
                            if line == "." {
                                in_data = false;
                                inbox.lock().unwrap().push(std::mem::take(&mut message));
                                write.write_all(b"250 queued\r\n").await.ok();
                            } else {
                                message.push_str(&line);
                                message.push('\n');
                            }
                            continue;
                        }
                        let command = line.to_uppercase();
                        let reply: &str = if command.starts_with("EHLO") || command.starts_with("HELO") {
                            "250 fake\r\n"
                        } else if command.starts_with("DATA") {
                            match reject_with {
                                Some(rejection) => {
                                    write.write_all(format!("{rejection}\r\n").as_bytes()).await.ok();
                                    continue;
                                }
                                None => {
                                    in_data = true;
                                    "354 go ahead\r\n"
                                }
                            }
                        } else if command.starts_with("QUIT") {
                            write.write_all(b"221 bye\r\n").await.ok();
                            return;
                        } else {
                            "250 ok\r\n"
                        };
                        write.write_all(reply.as_bytes()).await.ok();
                    }
                });
            }
        });
        (port, inbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(port: u16) -> SmtpSettings {
        SmtpSettings {
            host: "127.0.0.1".to_owned(),
            port,
            from_address: "noreply@recipe-box.local".to_owned(),
            user: String::new(),
            password: "hunter2".to_owned(),
            use_tls: false,
        }
    }

    #[tokio::test]
    async fn a_message_goes_to_the_relay_as_plain_text_with_the_subject_and_recipient() {
        let (port, inbox) = fake::relay(None).await;

        send_email(&settings(port), "cook@example.com", "RecipeBox — Hi", "Hello there.\n").await.unwrap();

        let received = inbox.lock().unwrap();
        assert_eq!(received.len(), 1);
        let text = &received[0];
        assert!(text.contains("To: cook@example.com"), "{text}");
        assert!(text.contains("From: noreply@recipe-box.local"), "{text}");
        assert!(text.to_lowercase().contains("subject:"), "{text}");
        assert!(text.contains("Hello there."), "{text}");
        assert!(text.contains("text/plain"), "{text}");
    }

    #[tokio::test]
    async fn an_unreachable_or_rejecting_relay_is_a_delivery_error_that_never_shows_the_password() {
        let nothing_listening = send_email(&settings(1), "cook@example.com", "s", "b").await.unwrap_err();
        let (port, _) = fake::relay(Some("550 mailbox unavailable")).await;
        let rejected = send_email(&settings(port), "cook@example.com", "s", "b").await.unwrap_err();

        assert!(
            nothing_listening.to_string().starts_with("Could not send through the SMTP relay \"127.0.0.1\" port 1: "),
            "{nothing_listening}"
        );
        assert!(rejected.to_string().contains("port"), "{rejected}");
        for error in [nothing_listening, rejected] {
            assert!(!error.to_string().contains("hunter2"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_bad_address_is_refused_before_connecting() {
        let error = send_email(&settings(1), "not an address", "s", "b").await.unwrap_err();

        assert!(error.to_string().contains("To address is not valid"), "{error}");
    }

    #[test]
    fn debug_hides_the_password() {
        assert!(!format!("{:?}", settings(25)).contains("hunter2"));
    }
}
