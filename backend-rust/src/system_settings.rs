//! Server-wide settings kept in the database, with secrets encrypted by the app: today just
//! the outbound SMTP relay. Port of `backend/app/services/system_settings.py`; the stored
//! JSON and the Fernet encryption are the same, so either backend reads what the other saved.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use fernet::Fernet;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use crate::config::MailConfig;
use crate::mail::SmtpSettings;

const SMTP_SETTINGS_KEY: &str = "smtp";

/// What an admin sees: never the password, only whether one is set.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SmtpSettingsView {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub use_tls: bool,
    pub from_address: String,
    pub password_set: bool,
    /// `environment` until an admin saves settings, then `database`.
    pub source: &'static str,
}

#[derive(Debug)]
pub enum SettingsError {
    Database(sqlx::Error),
    /// The stored value is unreadable: saved under another `SECRET_KEY`, or corrupt.
    Unreadable(String),
}

impl From<sqlx::Error> for SettingsError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// The stored shape. `password` is a Fernet token, empty when none is set.
#[derive(Serialize, Deserialize)]
struct Stored {
    host: String,
    port: u16,
    user: String,
    #[serde(default)]
    password: String,
    use_tls: bool,
    from_address: String,
}

/// What an admin submits. `password`: `None` keeps the stored one, `""` clears it.
pub struct SmtpUpdate {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub use_tls: bool,
    pub from_address: String,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `Fernet(urlsafe_b64encode(sha256(SECRET_KEY)))`: the key derivation the Python backend uses.
fn cipher(mail: &MailConfig) -> Fernet {
    let key = URL_SAFE.encode(Sha256::digest(mail.secret_key().as_bytes()));
    Fernet::new(&key).expect("a base64 SHA-256 digest is a valid Fernet key")
}

async fn stored(connection: &mut PgConnection) -> Result<Option<Stored>, SettingsError> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = $1").bind(SMTP_SETTINGS_KEY).fetch_optional(connection).await?;
    value
        .map(|json| {
            serde_json::from_str(&json)
                .map_err(|error| SettingsError::Unreadable(format!("the stored SMTP settings are not valid JSON: {error}")))
        })
        .transpose()
}

pub async fn view(connection: &mut PgConnection, mail: &MailConfig) -> Result<SmtpSettingsView, SettingsError> {
    Ok(match stored(connection).await? {
        None => {
            let defaults = &mail.smtp_defaults;
            SmtpSettingsView {
                host: defaults.host.clone(),
                port: defaults.port,
                user: defaults.user.clone(),
                use_tls: defaults.use_tls,
                from_address: defaults.from_address.clone(),
                password_set: !defaults.password.is_empty(),
                source: "environment",
            }
        }
        Some(saved) => SmtpSettingsView {
            host: saved.host,
            port: saved.port,
            user: saved.user,
            use_tls: saved.use_tls,
            from_address: saved.from_address,
            password_set: !saved.password.is_empty(),
            source: "database",
        },
    })
}

/// The relay to send through: what an admin saved, else the environment's.
pub async fn effective_config(connection: &mut PgConnection, mail: &MailConfig) -> Result<SmtpSettings, SettingsError> {
    let Some(saved) = stored(connection).await? else {
        return Ok(mail.smtp_defaults.clone());
    };
    let password = if saved.password.is_empty() {
        String::new()
    } else {
        let decrypted = cipher(mail)
            .decrypt(&saved.password)
            .map_err(|_| SettingsError::Unreadable("the stored SMTP password cannot be decrypted with this SECRET_KEY".to_owned()))?;
        String::from_utf8(decrypted).map_err(|_| SettingsError::Unreadable("the stored SMTP password is not text".to_owned()))?
    };
    Ok(SmtpSettings {
        host: saved.host,
        port: saved.port,
        user: saved.user,
        password,
        use_tls: saved.use_tls,
        from_address: saved.from_address,
    })
}

pub async fn save(connection: &mut PgConnection, mail: &MailConfig, update: SmtpUpdate) -> Result<SmtpSettingsView, SettingsError> {
    let existing_password = stored(&mut *connection).await?.map(|saved| saved.password).unwrap_or_default();
    let password = match update.password {
        None => existing_password,
        Some(password) if password.is_empty() => String::new(),
        Some(password) => cipher(mail).encrypt(password.as_bytes()),
    };
    let value = serde_json::to_string(&Stored {
        host: update.host,
        port: update.port,
        user: update.user,
        password,
        use_tls: update.use_tls,
        from_address: update.from_address,
    })
    .expect("settings serialize");
    // An upsert, so two admins saving together can't both try to insert the row.
    sqlx::query(
        "INSERT INTO system_settings (key, value) VALUES ($1, $2) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(SMTP_SETTINGS_KEY)
    .bind(value)
    .execute(&mut *connection)
    .await?;
    view(connection, mail).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cipher_reads_a_token_python_wrote_and_python_reads_ours() {
        // `Fernet(urlsafe_b64encode(sha256(b"test-secret-key").digest())).encrypt(b"relay-password")`
        let mail = crate::config::test_mail();
        let ours = cipher(&mail).encrypt(b"relay-password");

        let backend = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend");
        let Ok(output) = std::process::Command::new("uv")
            .args(["run", "--frozen", "python", "-c"])
            .arg(
                "import sys, base64, hashlib; from cryptography.fernet import Fernet; \
                 f = Fernet(base64.urlsafe_b64encode(hashlib.sha256(sys.argv[1].encode()).digest())); \
                 print(f.decrypt(sys.argv[2].encode()).decode()); print(f.encrypt(b'from-python').decode())",
            )
            .arg(mail.secret_key())
            .arg(&ours)
            .current_dir(backend)
            .output()
        else {
            eprintln!("skipped: uv is not on PATH");
            return;
        };

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("relay-password"), "{}", String::from_utf8_lossy(&output.stderr));
        let from_python = lines.next().expect("python's token");
        assert_eq!(cipher(&mail).decrypt(from_python).unwrap(), b"from-python");
    }
}
