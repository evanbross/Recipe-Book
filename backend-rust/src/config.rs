use std::env::{self, VarError};
use std::error::Error;
use std::fmt;

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug)]
pub enum ConfigError {
    Missing(&'static str),
    NotUnicode(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(
                formatter,
                "{name} is not set. main.py passes it when RECIPE_BACKEND=rust; \
                 when running backend-rust directly, export it yourself"
            ),
            Self::NotUnicode(name) => write!(formatter, "{name} is not valid unicode"),
        }
    }
}

impl Error for ConfigError {}

// ai: claude-sonnet-5-5 | 2026-12-17
/// What handlers read at request time (the database URL is kept out: it holds the password).
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Origins allowed to write: the app's own, plus the configured CORS ones.
    pub trusted_origins: Vec<String>,
    /// Where the browser reaches this API through Caddy (`/api`); stored images live under it.
    pub api_public_prefix: String,
}

impl RuntimeConfig {
    /// `public_url` and `cors_origins` as the Python `Settings` hold them. Trailing slashes
    /// are dropped and blanks ignored, like `_TRUSTED_ORIGINS` in backend/app/main.py.
    fn new(public_url: &str, cors_origins: &str, api_public_prefix: String) -> Self {
        let trusted_origins = std::iter::once(public_url)
            .chain(cors_origins.split(','))
            .map(|origin| origin.trim().trim_end_matches('/').to_owned())
            .filter(|origin| !origin.is_empty())
            .collect();
        Self { trusted_origins, api_public_prefix }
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
        formatter
            .debug_struct("StorageConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// How to reach Claude. The key is a credential, so `Debug` hides it.
#[derive(Clone)]
pub struct ClaudeConfig {
    pub api_key: String,
    pub model: String,
    pub base_url: String,
}

impl fmt::Debug for ClaudeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaudeConfig")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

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

impl Settings {
    /// The values main.py resolves from the Python backend's `Settings` and passes down, so
    /// the rules for resolving them (`DATABASE_URL` or the `POSTGRES_*` parts, the public URL
    /// default) live in one place instead of being re-implemented here.
    pub fn from_env() -> Result<Self, ConfigError> {
        let database_url = required("DATABASE_URL")?;
        if database_url.trim().is_empty() {
            return Err(ConfigError::Missing("DATABASE_URL"));
        }
        Ok(Self {
            database_url,
            storage: StorageConfig {
                endpoint: required("MINIO_ENDPOINT")?,
                access_key: required("MINIO_ACCESS_KEY")?,
                secret_key: required("MINIO_SECRET_KEY")?,
                bucket: required("MINIO_BUCKET_NAME")?,
            },
            claude: ClaudeConfig {
                api_key: required("ANTHROPIC_API_KEY")?,
                model: required("CLAUDE_MODEL")?,
                base_url: ANTHROPIC_API_URL.to_owned(),
            },
            runtime: RuntimeConfig::new(
                &required("APP_PUBLIC_URL")?,
                &required("CORS_ORIGINS")?,
                required("API_PUBLIC_PREFIX")?,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusts_the_public_url_and_each_cors_origin_without_trailing_slashes() {
        let config = RuntimeConfig::new(
            "http://recipe-box.localhost",
            " http://localhost:5173/ ,http://localhost:5174,, ",
            "/api".to_owned(),
        );

        assert_eq!(
            config.trusted_origins,
            ["http://recipe-box.localhost", "http://localhost:5173", "http://localhost:5174"]
        );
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
                base_url: "https://api.anthropic.com".to_owned(),
            },
            runtime: RuntimeConfig { trusted_origins: vec![], api_public_prefix: "/api".to_owned() },
        };

        let shown = format!("{settings:?}");

        for secret in ["hunter2", "AKIDEXAMPLE", "s3cr3tkey", "sk-ant-leaky"] {
            assert!(!shown.contains(secret), "{secret} leaked into {shown}");
        }
        assert!(shown.contains("recipe-images"));
    }
}
