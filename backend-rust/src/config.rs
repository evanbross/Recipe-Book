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

#[derive(Debug)]
pub struct Settings {
    /// Never logged or put in an error: it carries the password.
    pub database_url: String,
    pub runtime: RuntimeConfig,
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
