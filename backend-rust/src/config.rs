use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

use crate::environment::Environment;
use crate::gmail_quota::QuotaPacer;
use crate::mail::SmtpSettings;

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug)]
pub enum ConfigError {
    Missing(&'static str),
    NotUnicode(&'static str),
    NotANumber(&'static str),
    NotABoolean(&'static str),
    NoDatabase,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(formatter, "{name} is not set. Put it in .env (see .env.example) or the environment"),
            Self::NotUnicode(name) => write!(formatter, "{name} is not valid unicode"),
            Self::NotANumber(name) => write!(formatter, "{name} is not a whole number"),
            Self::NotABoolean(name) => write!(formatter, "{name} is not true or false"),
            Self::NoDatabase => write!(
                formatter,
                "the database is not configured. Set DATABASE_URL, or all of POSTGRES_HOST, POSTGRES_DB, \
                 POSTGRES_USER and POSTGRES_PASSWORD"
            ),
        }
    }
}

impl Error for ConfigError {}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Sign-in settings.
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

/// `AUTH_ALLOWED_EMAILS` / `AUTH_ADMIN_EMAILS`: comma-separated, trimmed, lower-cased, blanks dropped.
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
    /// Shared by every Gmail connection: the limit is per account, not per request.
    pub quota: Arc<QuotaPacer>, // ai: claude-sonnet-5-6 | 2027-01-01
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

// ai: claude-sonnet-5-6 | 2026-12-30
/// The hostname label under `.localhost` that the dev Caddy serves this app at.
pub const DEFAULT_APP_NAME: &str = "recipe-box";

/// Used when `CLAUDE_MODEL` is unset.
const DEFAULT_MODEL: &str = "claude-sonnet-5-5";

// ai: claude-sonnet-5-6 | 2026-12-30
/// The variable's text, if it is set.
fn optional<'a>(environment: &'a Environment, name: &'static str) -> Result<Option<&'a str>, ConfigError> {
    environment.get(name).map(|value| value.to_str().ok_or(ConfigError::NotUnicode(name))).transpose()
}

fn required(environment: &Environment, name: &'static str) -> Result<String, ConfigError> {
    optional(environment, name)?.map(str::to_owned).ok_or(ConfigError::Missing(name))
}

/// The variable, or `default` when it is unset. Set but empty stays empty.
fn text(environment: &Environment, name: &'static str, default: &str) -> Result<String, ConfigError> {
    Ok(optional(environment, name)?.unwrap_or(default).to_owned())
}

fn number<T: std::str::FromStr>(environment: &Environment, name: &'static str, default: T) -> Result<T, ConfigError> {
    match optional(environment, name)? {
        Some(value) => value.trim().parse().map_err(|_| ConfigError::NotANumber(name)),
        None => Ok(default),
    }
}

fn boolean(environment: &Environment, name: &'static str, default: bool) -> Result<bool, ConfigError> {
    let Some(value) = optional(environment, name)? else { return Ok(default) };
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::NotABoolean(name)),
    }
}

/// A file named by the variable, or else `credentials/<file>` beside `.env`.
fn credential_file(environment: &Environment, name: &str, file: &str) -> PathBuf {
    environment.get(name).map_or_else(|| environment.root().join("credentials").join(file), PathBuf::from)
}

// ai: claude-sonnet-5-6 | 2026-12-30
/// `DATABASE_URL`, or one built from the `POSTGRES_*` parts. `migrate` needs only this.
///
/// # Errors
/// Neither form is complete.
pub fn database_url(environment: &Environment) -> Result<String, ConfigError> {
    let filled = |name: &'static str| Ok(optional(environment, name)?.filter(|value| !value.trim().is_empty()));
    if let Some(url) = filled("DATABASE_URL")? {
        return Ok(url.to_owned());
    }
    let (Some(host), Some(database), Some(user), Some(password)) =
        (filled("POSTGRES_HOST")?, filled("POSTGRES_DB")?, filled("POSTGRES_USER")?, filled("POSTGRES_PASSWORD")?)
    else {
        return Err(ConfigError::NoDatabase);
    };
    let port: u16 = number(environment, "POSTGRES_PORT", 5432)?;
    let encoded = |value: &str| utf8_percent_encode(value, NON_ALPHANUMERIC).to_string();
    let mut url = format!("postgresql://{}:{}@{host}:{port}/{database}", encoded(user), encoded(password));
    let ssl_mode = text(environment, "POSTGRES_SSLMODE", "prefer")?;
    if !ssl_mode.is_empty() {
        url.push_str("?sslmode=");
        url.push_str(&ssl_mode);
    }
    Ok(url)
}

// ai: claude-sonnet-5-6 | 2026-12-30
/// The image store from the `MINIO_*` variables. `backup-images` needs only this.
///
/// # Errors
/// One of them is missing.
pub fn storage_config(environment: &Environment) -> Result<StorageConfig, ConfigError> {
    Ok(StorageConfig {
        endpoint: required(environment, "MINIO_ENDPOINT")?,
        access_key: required(environment, "MINIO_ACCESS_KEY")?,
        secret_key: required(environment, "MINIO_SECRET_KEY")?,
        bucket: required(environment, "MINIO_BUCKET_NAME")?,
    })
}

impl Settings {
    // ai: claude-sonnet-5-6 | 2026-12-30
    /// Everything the API is configured with, defaults filled in.
    ///
    /// # Errors
    /// A required variable is missing, or one has a value of the wrong kind.
    pub fn load(environment: &Environment) -> Result<Self, ConfigError> {
        let app_name = text(environment, "CADDY_APP_NAME", DEFAULT_APP_NAME)?;
        let public_url = optional(environment, "APP_PUBLIC_URL")?
            .filter(|url| !url.is_empty())
            .map_or_else(|| format!("http://{app_name}.localhost"), str::to_owned)
            .trim_end_matches('/')
            .to_owned();
        Ok(Self {
            database_url: database_url(environment)?,
            storage: storage_config(environment)?,
            claude: ClaudeConfig {
                api_key: required(environment, "ANTHROPIC_API_KEY")?,
                model: text(environment, "CLAUDE_MODEL", DEFAULT_MODEL)?,
                scan_model: optional(environment, "CLAUDE_SCAN_MODEL")?
                    .filter(|model| !model.trim().is_empty())
                    .unwrap_or(DEFAULT_SCAN_MODEL)
                    .to_owned(),
                base_url: ANTHROPIC_API_URL.to_owned(),
            },
            runtime: RuntimeConfig::new(
                &public_url,
                &text(environment, "CORS_ORIGINS", "http://localhost:5174")?,
                text(environment, "API_PUBLIC_PREFIX", "/api")?,
                AuthConfig {
                    public_url: public_url.clone(),
                    session_lifetime_days: number(environment, "SESSION_LIFETIME_DAYS", 30)?,
                    reauth_window_minutes: number(environment, "REAUTH_WINDOW_MINUTES", 10)?,
                    allowed_emails: email_set(&text(environment, "AUTH_ALLOWED_EMAILS", "")?),
                    admin_emails: email_set(&text(environment, "AUTH_ADMIN_EMAILS", "")?),
                    default_tenant_slug: text(environment, "DEFAULT_TENANT_SLUG", "default")?,
                    google_credentials_file: credential_file(environment, "GOOGLE_CREDENTIALS_FILE", "google_credentials.json"),
                },
                MailConfig::new(
                    SmtpSettings {
                        host: text(environment, "SMTP_HOST", "localhost")?,
                        port: number(environment, "SMTP_PORT", 11025)?,
                        user: text(environment, "SMTP_USER", "")?,
                        password: text(environment, "SMTP_PASSWORD", "")?,
                        use_tls: boolean(environment, "SMTP_USE_TLS", false)?,
                        from_address: text(environment, "SMTP_FROM_ADDRESS", "noreply@recipe-box.local")?,
                    },
                    required(environment, "SECRET_KEY")?,
                ),
                EmailScanConfig {
                    token_file: credential_file(environment, "GOOGLE_TOKEN_FILE", "gmail_token.json"),
                    labels: text(environment, "EMAIL_SCAN_LABELS", "Cooking")?,
                    inbox_lookback_days: number(environment, "EMAIL_SCAN_INBOX_LOOKBACK_DAYS", 30)?,
                    max_per_folder: number(environment, "EMAIL_SCAN_MAX_PER_FOLDER", 50)?,
                    gmail_api_base: GMAIL_API_URL.to_owned(),
                    quota: Arc::new(QuotaPacer::new()),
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
        quota: Arc::new(QuotaPacer::unlimited()),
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

// ai: claude-sonnet-5-6 | 2026-12-30
#[cfg(test)]
mod resolution_tests {
    use percent_encoding::percent_decode_str;

    use super::*;

    const REQUIRED: [(&str, &str); 7] = [
        ("DATABASE_URL", "postgresql://u:p@db/recipes"),
        ("ANTHROPIC_API_KEY", "key"),
        ("MINIO_ENDPOINT", "http://store:9000"),
        ("MINIO_ACCESS_KEY", "access"),
        ("MINIO_SECRET_KEY", "secret"),
        ("MINIO_BUCKET_NAME", "bucket"),
        ("SECRET_KEY", "app-secret"),
    ];

    fn load(extra: &[(&str, &str)]) -> Result<Settings, ConfigError> {
        Settings::load(&Environment::from_pairs(&[&REQUIRED[..], extra].concat()))
    }

    #[test]
    fn only_the_credentials_have_to_be_set() {
        let settings = load(&[]).expect("defaults");
        let runtime = &settings.runtime;

        assert_eq!(settings.claude.model, DEFAULT_MODEL);
        assert_eq!(settings.claude.scan_model, DEFAULT_SCAN_MODEL);
        assert_eq!(runtime.api_public_prefix, "/api");
        assert_eq!(runtime.trusted_origins, ["http://recipe-box.localhost", "http://localhost:5174"]);
        assert_eq!(runtime.auth.public_url, "http://recipe-box.localhost");
        assert_eq!((runtime.auth.session_lifetime_days, runtime.auth.reauth_window_minutes), (30, 10));
        assert!(runtime.auth.allowed_emails.is_empty() && runtime.auth.admin_emails.is_empty());
        assert_eq!(runtime.auth.default_tenant_slug, "default");
        assert_eq!(runtime.auth.google_credentials_file, PathBuf::from("project/credentials/google_credentials.json"));
        let smtp = &runtime.mail.smtp_defaults;
        assert_eq!((smtp.host.as_str(), smtp.port, smtp.use_tls), ("localhost", 11025, false));
        assert_eq!((smtp.user.as_str(), smtp.password.as_str()), ("", ""));
        assert_eq!(smtp.from_address, "noreply@recipe-box.local");
        let scan = &runtime.email_scan;
        assert_eq!(scan.token_file, PathBuf::from("project/credentials/gmail_token.json"));
        assert_eq!((scan.labels.as_str(), scan.inbox_lookback_days, scan.max_per_folder), ("Cooking", 30, 50));
    }

    #[test]
    fn set_values_replace_the_defaults() {
        let settings = load(&[
            ("CADDY_APP_NAME", "other"),
            ("APP_PUBLIC_URL", ""),
            ("CORS_ORIGINS", ""),
            ("SMTP_USE_TLS", "True"),
            ("GOOGLE_TOKEN_FILE", "/data/token.json"),
        ])
        .expect("settings");

        assert_eq!(settings.runtime.trusted_origins, ["http://other.localhost"], "an empty CORS list stays empty");
        assert!(settings.runtime.mail.smtp_defaults.use_tls);
        assert_eq!(settings.runtime.email_scan.token_file, PathBuf::from("/data/token.json"));
        let public = load(&[("APP_PUBLIC_URL", "https://recipes.example/")]).expect("settings");
        assert_eq!(public.runtime.auth.public_url, "https://recipes.example");
    }

    #[test]
    fn a_missing_credential_or_a_value_of_the_wrong_kind_is_named() {
        let missing = Settings::load(&Environment::from_pairs(&REQUIRED[..6])).err();

        assert!(matches!(missing, Some(ConfigError::Missing("SECRET_KEY"))));
        assert!(matches!(load(&[("SMTP_PORT", "mail")]).err(), Some(ConfigError::NotANumber("SMTP_PORT"))));
        assert!(matches!(load(&[("SMTP_USE_TLS", "maybe")]).err(), Some(ConfigError::NotABoolean("SMTP_USE_TLS"))));
    }

    const PARTS: [(&str, &str); 4] =
        [("POSTGRES_HOST", "db.example"), ("POSTGRES_DB", "recipes"), ("POSTGRES_USER", "cook"), ("POSTGRES_PASSWORD", "p@s/s:w d%")];

    #[test]
    fn the_database_url_is_built_from_its_parts_with_the_password_encoded() {
        let url = database_url(&Environment::from_pairs(&PARTS)).expect("url");

        let parsed = reqwest::Url::parse(&url).expect("a valid URL");
        assert_eq!((parsed.host_str(), parsed.port(), parsed.path()), (Some("db.example"), Some(5432), "/recipes"));
        assert_eq!(parsed.query(), Some("sslmode=prefer"));
        let password = parsed.password().expect("password");
        assert_eq!(percent_decode_str(password).decode_utf8().expect("utf-8"), "p@s/s:w d%");
    }

    #[test]
    fn a_whole_database_url_wins_over_the_parts() {
        let both = [&PARTS[..], &[("DATABASE_URL", "postgresql://whole/url")]].concat();

        assert_eq!(database_url(&Environment::from_pairs(&both)).expect("url"), "postgresql://whole/url");
    }

    #[test]
    fn an_incomplete_database_configuration_is_refused() {
        let blank_url = [("DATABASE_URL", " "), PARTS[0], PARTS[1], PARTS[2]];

        assert!(matches!(database_url(&Environment::from_pairs(&blank_url)).err(), Some(ConfigError::NoDatabase)));
    }
}
