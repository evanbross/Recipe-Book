use std::fmt;
use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::types::{Delete, ObjectIdentifier};

use crate::config::StorageConfig;

/// MinIO ignores the region, but the signer needs one (the Python client uses the same).
const REGION: &str = "us-east-1";
/// How long to wait for a connection, and for any one call, before giving up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
/// Calls the SDK makes per request: one retry absorbs a dropped pooled connection. Its
/// default is more, which would turn the timeouts above into ~minutes when storage is down.
const MAX_ATTEMPTS: u32 = 2;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Why a storage call failed, in words that are safe to log (never the credentials).
#[derive(Debug)]
pub struct StorageError(String);

impl fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StorageError {}

/// One stored object.
pub struct StoredObject {
    pub content: Vec<u8>,
    pub content_type: String,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// The private MinIO bucket recipe images live in (path-style S3, like the Python
/// `services/storage.py`). Cloning is cheap: the SDK client is a shared handle.
#[derive(Clone)]
pub struct Storage {
    client: Client,
    bucket: String,
}

impl Storage {
    pub fn new(config: &StorageConfig) -> Self {
        let credentials = Credentials::new(&config.access_key, &config.secret_key, None, None, "recipe-box");
        let sdk_config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(REGION))
            .endpoint_url(&config.endpoint)
            .credentials_provider(credentials)
            .force_path_style(true)
            .retry_config(RetryConfig::standard().with_max_attempts(MAX_ATTEMPTS))
            .timeout_config(
                TimeoutConfig::builder()
                    .connect_timeout(CONNECT_TIMEOUT)
                    .operation_timeout(OPERATION_TIMEOUT)
                    .build(),
            )
            .build();
        Self { client: Client::from_conf(sdk_config), bucket: config.bucket.clone() }
    }

    /// Startup check, like Python's `check_connectivity`: MinIO answers and the bucket exists.
    pub async fn check(&self) -> Result<(), StorageError> {
        match self.client.head_bucket().bucket(&self.bucket).send().await {
            Ok(_) => Ok(()),
            Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => Err(StorageError(format!(
                "MinIO bucket '{}' does not exist. Create it in the MinIO console before starting the app.",
                self.bucket
            ))),
            Err(error) => Err(StorageError(format!("MinIO health check failed: {}", describe(&error)))),
        }
    }

    /// The object under `key`, or `None` if there is no such key.
    pub async fn get(&self, key: &str) -> Result<Option<StoredObject>, StorageError> {
        let output = match self.client.get_object().bucket(&self.bucket).key(key).send().await {
            Ok(output) => output,
            Err(error) if error.as_service_error().is_some_and(|e| e.is_no_such_key()) => return Ok(None),
            Err(error) => return Err(StorageError(describe(&error))),
        };
        let content_type =
            output.content_type().filter(|kind| !kind.is_empty()).unwrap_or("application/octet-stream").to_owned();
        let content = output.body.collect().await.map_err(|error| StorageError(describe(&error)))?.to_vec();
        Ok(Some(StoredObject { content, content_type }))
    }

    /// Deletes the objects. A key that isn't there is not an error (S3 semantics); a key the
    /// store refused to delete is, since the object would be left behind.
    pub async fn delete(&self, keys: &[&str]) -> Result<(), StorageError> {
        if keys.is_empty() {
            return Ok(());
        }
        let objects = keys
            .iter()
            .map(|key| ObjectIdentifier::builder().key(*key).build().map_err(|error| StorageError(describe(&error))))
            .collect::<Result<Vec<_>, _>>()?;
        let delete = Delete::builder()
            .set_objects(Some(objects))
            .build()
            .map_err(|error| StorageError(describe(&error)))?;
        let output = self
            .client
            .delete_objects()
            .bucket(&self.bucket)
            .delete(delete)
            .send()
            .await
            .map_err(|error| StorageError(describe(&error)))?;
        if let Some(failed) = output.errors().first() {
            return Err(StorageError(format!(
                "MinIO would not delete {:?}: {}",
                failed.key().unwrap_or_default(),
                failed.message().unwrap_or("no reason given")
            )));
        }
        Ok(())
    }

    /// Test seam: the raw client, to seed and inspect a throwaway bucket.
    #[cfg(test)]
    pub fn client(&self) -> &Client {
        &self.client
    }

    #[cfg(test)]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }
}

/// An SDK error with its cause chain, which the top-level message ("service error") lacks.
fn describe(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
