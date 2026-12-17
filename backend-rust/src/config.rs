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
/// The Postgres URL. Never logged or put in an error: it carries the password.
///
/// The schema and the URL's own resolution (`DATABASE_URL`, or the `POSTGRES_*` parts) belong
/// to the Python backend's `Settings`, so main.py resolves it there and hands the result over
/// rather than this crate re-implementing that.
pub fn database_url() -> Result<String, ConfigError> {
    const NAME: &str = "DATABASE_URL";
    match env::var(NAME) {
        Ok(url) if !url.trim().is_empty() => Ok(url),
        Ok(_) | Err(VarError::NotPresent) => Err(ConfigError::Missing(NAME)),
        Err(VarError::NotUnicode(_)) => Err(ConfigError::NotUnicode(NAME)),
    }
}
