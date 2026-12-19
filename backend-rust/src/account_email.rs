//! The emails an account gets: verify a new password sign-up, or point someone who already
//! has an account at a reset link. Plain text only. Port of
//! `backend/app/services/account_email.py`.

use sqlx::PgPool;

use crate::config::{AuthConfig, MailConfig};
use crate::mail::{SmtpDeliveryError, send_email};
use crate::system_settings::{self, SettingsError};

const SUBJECT_PREFIX: &str = "RecipeBox — ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailKind {
    Verification,
    AlreadyRegistered,
    PasswordReset,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// An email a service decided to send, handed to the route to send after it commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailToSend {
    pub kind: EmailKind,
    pub to: String,
    /// Carries the raw single-use token, which only ever leaves the server in the email.
    pub link: String,
}

pub fn verify_email_link(config: &AuthConfig, token: &str) -> String {
    format!("{}/verify-email?token={token}", config.public_url)
}

pub fn reset_password_link(config: &AuthConfig, token: &str) -> String {
    format!("{}/reset-password?token={token}", config.public_url)
}

/// The subject (after the app prefix) and the body.
fn compose(email: &EmailToSend) -> (&'static str, String) {
    let link = &email.link;
    match email.kind {
        EmailKind::Verification => (
            "Confirm your email address",
            format!(
                "Someone (hopefully you) signed up for RecipeBox with this email address.\n\n\
                 To finish creating your account, open this link within 24 hours:\n\n{link}\n\n\
                 If this wasn't you, ignore this email and no account will be created.\n"
            ),
        ),
        EmailKind::AlreadyRegistered => (
            "You already have an account",
            format!(
                "Someone (hopefully you) tried to sign up for RecipeBox with this email address, \
                 but it already has an account.\n\n\
                 Sign in the way you usually do. If you've forgotten your password, set a new one \
                 within the next hour here:\n\n{link}\n\n\
                 If this wasn't you, ignore this email; nothing has changed.\n"
            ),
        ),
        EmailKind::PasswordReset => (
            "Reset your password",
            format!(
                "Someone (hopefully you) asked to reset the RecipeBox password for this email address.\n\n\
                 To choose a new password, open this link within the next hour:\n\n{link}\n\n\
                 Resetting signs you out everywhere else. If this wasn't you, ignore this email; \
                 your password hasn't changed.\n"
            ),
        ),
    }
}

#[derive(Debug)]
pub enum SendError {
    /// The relay never accepted the message; `mail` has already logged why.
    Delivery,
    Settings(SettingsError),
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Sends after the caller has committed and is done with its database work: a send can take
/// the full SMTP timeout, so no connection is held while it waits. `None` means the service
/// decided not to send.
pub async fn send_account_email(pool: &PgPool, mail: &MailConfig, email: Option<EmailToSend>) -> Result<(), SendError> {
    let Some(email) = email else {
        return Ok(());
    };
    let relay = {
        let mut connection = pool.acquire().await.map_err(|error| SendError::Settings(error.into()))?;
        system_settings::effective_config(&mut connection, mail).await.map_err(SendError::Settings)?
    };
    let (subject, body) = compose(&email);
    send_email(&relay, &email.to, &format!("{SUBJECT_PREFIX}{subject}"), &body).await.map_err(|_: SmtpDeliveryError| SendError::Delivery)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_auth;

    #[test]
    fn links_point_at_the_apps_own_pages_with_the_token() {
        let config = test_auth();

        assert_eq!(verify_email_link(&config, "abc_-123"), "http://recipe-box.localhost/verify-email?token=abc_-123");
        assert_eq!(reset_password_link(&config, "abc_-123"), "http://recipe-box.localhost/reset-password?token=abc_-123");
    }

    #[test]
    fn each_kind_has_its_own_subject_and_carries_the_link() {
        let email = |kind| EmailToSend { kind, to: "cook@example.com".to_owned(), link: "http://x/y?token=t".to_owned() };

        for (kind, subject, hint) in [
            (EmailKind::Verification, "Confirm your email address", "within 24 hours"),
            (EmailKind::AlreadyRegistered, "You already have an account", "already has an account"),
            (EmailKind::PasswordReset, "Reset your password", "signs you out everywhere else"),
        ] {
            let (got_subject, body) = compose(&email(kind));
            assert_eq!(got_subject, subject);
            assert!(body.contains("http://x/y?token=t"), "{body}");
            assert!(body.to_lowercase().contains(&hint.to_lowercase()), "{body}");
        }
    }
}
