use std::collections::HashSet;
use std::env::{self, VarError};
use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use crate::mail::SmtpSettings;

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug)]
pub enum ConfigError {
    Missing(&'static str),
    NotUnicode(&'static str),
    NotANumber(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(
                formatter,
                "{name} is not set. main.py passes it; \
                 when running backend-rust directly, export it yourself"
            ),
            Self::NotUnicode(name) => write!(formatter, "{name} is not valid unicode"),
            Self::NotANumber(name) => write!(formatter, "{name} is not a whole number"),
        }
    }
}

impl Error for ConfigError {}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Sign-in settings, as backend/app/config.py resolves them (main.py passes them down).
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Where the browser reaches the app, no trailing slash (`settings.public_url`).
    pub public_url: String,
    pub session_lifetime_days: i64,
    /// Minutes after signing in (or re-confirming) during which sign-in methods can be changed.
    pub reauth_window_minutes: i64,
    /// Lower-cased emails that may sign in without an invite.
    pub allowed_emails: HashSet<String>,
    /// Lower-cased emails of server administrators.
    pub admin_emails: HashSet<String>,
    pub default_tenant_slug: String,
    pub google_credentials_file: PathBuf,
}

impl AuthConfig {
    /// The passkey relying-party id: the public URL's host. Derived, so passkeys and the
    /// session cookie can never end up on different hosts. `None` if the URL has no host.
    pub fn webauthn_rp_id(&self) -> Option<String> {
        reqwest::Url::parse(&self.public_url).ok()?.host_str().map(str::to_owned)
    }
}

/// `Settings.allowed_emails` / `.admin_emails`: comma-separated, trimmed, lower-cased, blanks dropped.
fn email_set(list: &str) -> HashSet<String> {
    list.split(',').map(|email| email.trim().to_lowercase()).filter(|email| !email.is_empty()).collect()
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Outbound mail and the key that protects settings stored in the database. Both are
/// credentials, so `Debug` shows neither.
#[derive(Clone)]
pub struct MailConfig {
    /// The relay from the environment, used until an admin saves one.
    pub smtp_defaults: SmtpSettings,
    secret_key: String,
}

impl MailConfig {
    pub fn new(smtp_defaults: SmtpSettings, secret_key: String) -> Self {
        Self { smtp_defaults, secret_key }
    }

    /// `SECRET_KEY`: the key database-stored secrets are encrypted under.
    pub fn secret_key(&self) -> &str {
        &self.secret_key
    }
}

impl fmt::Debug for MailConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("MailConfig").field("smtp_defaults", &self.smtp_defaults).finish_non_exhaustive()
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// The email scan's settings: where Gmail's saved token is, and the defaults the Settings
/// page's own saved values (in `app_settings`) override.
#[derive(Clone, Debug)]
pub struct EmailScanConfig {
    /// `gmail_token.json`, written when Gmail is connected.
    pub token_file: PathBuf,
    /// Comma-separated Gmail label names to scan (`EMAIL_SCAN_LABELS`).
    pub labels: String,
    pub inbox_lookback_days: i64,
    /// How many new messages one scan takes per folder; 0 means no limit.
    pub max_per_folder: i64,
    /// Where Gmail's API is. Only tests point it anywhere else.
    pub gmail_api_base: String,
}

/// Where the real Gmail API is.
const GMAIL_API_URL: &str = "https://gmail.googleapis.com";

// ai: claude-sonnet-5-5 | 2026-12-17
/// What handlers read at request time (the database URL is kept out: it holds the password).
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Origins allowed to write: the app's own, plus the configured CORS ones.
    pub trusted_origins: Vec<String>,
    /// Where the browser reaches this API through Caddy (`/api`); stored images live under it.
    pub api_public_prefix: String,
    pub auth: AuthConfig,
    pub mail: MailConfig,
    pub email_scan: EmailScanConfig,
}

impl RuntimeConfig {
    /// `public_url` and `cors_origins` as configured. Trailing slashes are dropped and
    /// blanks ignored.
    fn new(
        public_url: &str,
        cors_origins: &str,
        api_public_prefix: String,
        auth: AuthConfig,
        mail: MailConfig,
        email_scan: EmailScanConfig,
    ) -> Self {
        let trusted_origins = std::iter::once(public_url)
            .chain(cors_origins.split(','))
            .map(|origin| origin.trim().trim_end_matches('/').to_owned())
            .filter(|origin| !origin.is_empty())
            .collect();
        Self { trusted_origins, api_public_prefix, auth, mail, email_scan }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Where recipe images are stored (MinIO). The keys are credentials, so `Debug` hides them.
#[derive(Clone)]
pub struct StorageConfig {
    pub endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket: String,
}

impl fmt::Debug for StorageConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("StorageConfig").field("endpoint", &self.endpoint).field("bucket", &self.bucket).finish_non_exhaustive()
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// How to reach Claude. The key is a credential, so `Debug` hides it.
#[derive(Clone)]
pub struct ClaudeConfig {
    pub api_key: String,
    pub model: String,
    /// Reads the email scan's messages and linked pages.
    pub scan_model: String,
    pub base_url: String,
}

impl fmt::Debug for ClaudeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaudeConfig")
            .field("model", &self.model)
            .field("scan_model", &self.scan_model)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// Used when `CLAUDE_SCAN_MODEL` is unset or blank.
pub const DEFAULT_SCAN_MODEL: &str = "claude-haiku-5-5";

/// Where the real API is. Only tests point the client anywhere else.
const ANTHROPIC_API_URL: &str = "https://api.anthropic.com";

pub struct Settings {
    /// Never logged or put in an error: it carries the password.
    pub database_url: String,
    pub storage: StorageConfig,
    pub claude: ClaudeConfig,
    pub runtime: RuntimeConfig,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `Debug` that can't leak the database password or the storage keys into a log.
impl fmt::Debug for Settings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Settings")
            .field("storage", &self.storage)
            .field("claude", &self.claude)
            .field("runtime", &self.runtime)
            .finish_non_exhaustive()
    }
}

fn required(name: &'static str) -> Result<String, ConfigError> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(VarError::NotPresent) => Err(ConfigError::Missing(name)),
        Err(VarError::NotUnicode(_)) => Err(ConfigError::NotUnicode(name)),
    }
}

fn number(name: &'static str) -> Result<i64, ConfigError> {
    required(name)?.trim().parse().map_err(|_| ConfigError::NotANumber(name))
}

// ai: claude-sonnet-5-6 | 2026-12-30
/// `DATABASE_URL`, which `migrate` needs on its own.
pub fn database_url() -> Result<String, ConfigError> {
    let url = required("DATABASE_URL")?;
    if url.trim().is_empty() {
        return Err(ConfigError::Missing("DATABASE_URL"));
    }
    Ok(url)
}

impl Settings {
    /// The values main.py resolves from backend/app/config.py and passes down, so
    /// the rules for resolving them (`DATABASE_URL` or the `POSTGRES_*` parts, the public URL
    /// default) live in one place instead of being re-implemented here.
    pub fn from_env() -> Result<Self, ConfigError> {
        Ok(Self {
            database_url: database_url()?,
            storage: StorageConfig {
                endpoint: required("MINIO_ENDPOINT")?,
                access_key: required("MINIO_ACCESS_KEY")?,
                secret_key: required("MINIO_SECRET_KEY")?,
                bucket: required("MINIO_BUCKET_NAME")?,
            },
            claude: ClaudeConfig {
                api_key: required("ANTHROPIC_API_KEY")?,
                model: required("CLAUDE_MODEL")?,
                scan_model: env::var("CLAUDE_SCAN_MODEL")
                    .ok()
                    .filter(|model| !model.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_SCAN_MODEL.to_owned()),
                base_url: ANTHROPIC_API_URL.to_owned(),
            },
            runtime: RuntimeConfig::new(
                &required("APP_PUBLIC_URL")?,
                &required("CORS_ORIGINS")?,
                required("API_PUBLIC_PREFIX")?,
                AuthConfig {
                    public_url: required("APP_PUBLIC_URL")?.trim_end_matches('/').to_owned(),
                    session_lifetime_days: number("SESSION_LIFETIME_DAYS")?,
                    reauth_window_minutes: number("REAUTH_WINDOW_MINUTES")?,
                    allowed_emails: email_set(&required("AUTH_ALLOWED_EMAILS")?),
                    admin_emails: email_set(&required("AUTH_ADMIN_EMAILS")?),
                    default_tenant_slug: required("DEFAULT_TENANT_SLUG")?,
                    google_credentials_file: PathBuf::from(required("GOOGLE_CREDENTIALS_FILE")?),
                },
                MailConfig::new(
                    SmtpSettings {
                        host: required("SMTP_HOST")?,
                        port: u16::try_from(number("SMTP_PORT")?).map_err(|_| ConfigError::NotANumber("SMTP_PORT"))?,
                        user: required("SMTP_USER")?,
                        password: required("SMTP_PASSWORD")?,
                        use_tls: required("SMTP_USE_TLS")?.trim().eq_ignore_ascii_case("true"),
                        from_address: required("SMTP_FROM_ADDRESS")?,
                    },
                    required("SECRET_KEY")?,
                ),
                EmailScanConfig {
                    token_file: PathBuf::from(required("GOOGLE_TOKEN_FILE")?),
                    labels: required("EMAIL_SCAN_LABELS")?,
                    inbox_lookback_days: number("EMAIL_SCAN_INBOX_LOOKBACK_DAYS")?,
                    max_per_folder: number("EMAIL_SCAN_MAX_PER_FOLDER")?,
                    gmail_api_base: GMAIL_API_URL.to_owned(),
                },
            ),
        })
    }
}

#[cfg(test)]
pub fn test_mail() -> MailConfig {
    MailConfig::new(
        SmtpSettings {
            host: "127.0.0.1".to_owned(),
            port: 1,
            user: String::new(),
            password: String::new(),
            use_tls: false,
            from_address: "noreply@recipe-box.local".to_owned(),
        },
        "test-secret-key".to_owned(),
    )
}

#[cfg(test)]
pub fn test_email_scan() -> EmailScanConfig {
    EmailScanConfig {
        token_file: std::env::temp_dir().join(format!("rbx-gmail-token-{}.json", std::process::id())),
        labels: "Cooking".to_owned(),
        inbox_lookback_days: 30,
        max_per_folder: 50,
        gmail_api_base: GMAIL_API_URL.to_owned(),
    }
}

#[cfg(test)]
pub fn test_auth() -> AuthConfig {
    AuthConfig {
        public_url: "http://recipe-box.localhost".to_owned(),
        session_lifetime_days: 30,
        reauth_window_minutes: 10,
        allowed_emails: HashSet::new(),
        admin_emails: HashSet::new(),
        default_tenant_slug: "default".to_owned(),
        google_credentials_file: PathBuf::from("google_credentials.json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_lists_are_trimmed_lower_cased_and_blanks_dropped() {
        assert_eq!(email_set(""), HashSet::new());
        assert_eq!(email_set(" A@x.com, ,b@Y.com,"), HashSet::from(["a@x.com".to_owned(), "b@y.com".to_owned()]));
    }

    #[test]
    fn trusts_the_public_url_and_each_cors_origin_without_trailing_slashes() {
        let config = RuntimeConfig::new(
            "http://recipe-box.localhost",
            " http://localhost:5173/ ,http://localhost:5174,, ",
            "/api".to_owned(),
            test_auth(),
            test_mail(),
            test_email_scan(),
        );

        assert_eq!(config.trusted_origins, ["http://recipe-box.localhost", "http://localhost:5173", "http://localhost:5174"]);
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_the_password_or_the_storage_keys() {
        let settings = Settings {
            database_url: "postgresql://user:hunter2@db/recipes".to_owned(),
            storage: StorageConfig {
                endpoint: "http://localhost:9000".to_owned(),
                access_key: "AKIDEXAMPLE".to_owned(),
                secret_key: "s3cr3tkey".to_owned(),
                bucket: "recipe-images".to_owned(),
            },
            claude: ClaudeConfig {
                api_key: "sk-ant-leaky".to_owned(),
                model: "claude-sonnet-5-5".to_owned(),
                scan_model: DEFAULT_SCAN_MODEL.to_owned(),
                base_url: "https://api.anthropic.com".to_owned(),
            },
            runtime: RuntimeConfig {
                trusted_origins: vec![],
                api_public_prefix: "/api".to_owned(),
                auth: test_auth(),
                mail: test_mail(),
                email_scan: test_email_scan(),
            },
        };

        let shown = format!("{settings:?}");

        for secret in ["hunter2", "AKIDEXAMPLE", "s3cr3tkey", "sk-ant-leaky"] {
            assert!(!shown.contains(secret), "{secret} leaked into {shown}");
        }
        assert!(shown.contains("recipe-images"));
    }
}
