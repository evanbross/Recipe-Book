use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{Delete, ObjectIdentifier, Tag, Tagging};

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

// ai: claude-sonnet-5-6 | 2026-12-30
/// Everything stored about one object, which is what a backup keeps.
pub struct FullObject {
    pub content: Vec<u8>,
    pub content_type: String,
    pub metadata: BTreeMap<String, String>,
    pub tags: BTreeMap<String, String>,
}

/// Where `upload_image` put the original and its thumbnail.
pub struct StoredImages {
    pub image_key: String,
    pub thumbnail_key: String,
}

/// One stored object.
pub struct StoredObject {
    pub content: Vec<u8>,
    pub content_type: String,
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// An entry in the bucket's listing.
pub struct ListedObject {
    pub key: String,
    pub size: u64,
    /// Changes whenever the object is written again; `None` if the store doesn't say.
    pub version: Option<String>,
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
            .timeout_config(TimeoutConfig::builder().connect_timeout(CONNECT_TIMEOUT).operation_timeout(OPERATION_TIMEOUT).build())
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
        let content_type = output.content_type().filter(|kind| !kind.is_empty()).unwrap_or("application/octet-stream").to_owned();
        let content = output.body.collect().await.map_err(|error| StorageError(describe(&error)))?.to_vec();
        Ok(Some(StoredObject { content, content_type }))
    }

    // ai: claude-sonnet-5-6 | 2026-12-31
    /// Every object in the bucket, as the listing describes it: nothing is downloaded.
    pub async fn list(&self) -> Result<Vec<ListedObject>, StorageError> {
        let mut pages = self.client.list_objects_v2().bucket(&self.bucket).into_paginator().send();
        let mut objects = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|error| StorageError(describe(&error)))?;
            objects.extend(page.contents().iter().filter_map(|object| {
                let version = object
                    .e_tag()
                    .zip(object.last_modified())
                    .map(|(etag, modified)| format!("{etag} {}.{:09}", modified.secs(), modified.subsec_nanos()));
                let size = object.size().and_then(|size| u64::try_from(size).ok())?;
                Some(ListedObject { key: object.key()?.to_owned(), size, version })
            }));
        }
        Ok(objects)
    }

    // ai: claude-sonnet-5-6 | 2026-12-31
    /// The tags on the object under `key`.
    pub async fn tags(&self, key: &str) -> Result<BTreeMap<String, String>, StorageError> {
        let tagging = self
            .client
            .get_object_tagging()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| StorageError(format!("could not read the tags of {key:?}: {}", describe(&error))))?;
        Ok(tagging.tag_set().iter().map(|tag| (tag.key().to_owned(), tag.value().to_owned())).collect())
    }

    // ai: claude-sonnet-5-6 | 2026-12-30
    /// The object under `key` with its metadata and tags. A missing key is an error.
    pub async fn get_full(&self, key: &str) -> Result<FullObject, StorageError> {
        let failed = |error: &dyn std::error::Error| StorageError(format!("could not read {key:?}: {}", describe(error)));
        let output = self.client.get_object().bucket(&self.bucket).key(key).send().await.map_err(|error| failed(&error))?;
        let content_type = output.content_type().filter(|kind| !kind.is_empty()).unwrap_or("application/octet-stream").to_owned();
        let metadata = output.metadata().into_iter().flatten().map(|(name, value)| (name.clone(), value.clone())).collect();
        let content = output.body.collect().await.map_err(|error| failed(&error))?.to_vec();
        let tags = self.tags(key).await?;
        Ok(FullObject { content, content_type, metadata, tags })
    }

    // ai: claude-sonnet-5-6 | 2026-12-30
    /// Writes an object back under the key it had, with its metadata (made signable) and tags.
    pub async fn put_full(&self, key: &str, object: FullObject) -> Result<(), StorageError> {
        let metadata = sanitize_metadata(&object.metadata);
        self.put(key, object.content, &object.content_type, &metadata).await?;
        if object.tags.is_empty() {
            return Ok(());
        }
        let failed = |error: &dyn std::error::Error| StorageError(format!("could not tag {key:?}: {}", describe(error)));
        let mut tagging = Tagging::builder();
        for (name, value) in &object.tags {
            tagging = tagging.tag_set(Tag::builder().key(name).value(value).build().map_err(|error| failed(&error))?);
        }
        let tagging = tagging.build().map_err(|error| failed(&error))?;
        self.client.put_object_tagging().bucket(&self.bucket).key(key).tagging(tagging).send().await.map_err(|error| failed(&error))?;
        Ok(())
    }

    // ai: claude-sonnet-5-6 | 2026-12-30
    /// Creates the bucket if it isn't there. Returns whether it did.
    pub async fn create_bucket_if_missing(&self) -> Result<bool, StorageError> {
        match self.client.head_bucket().bucket(&self.bucket).send().await {
            Ok(_) => return Ok(false),
            Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => {}
            Err(error) => return Err(StorageError(describe(&error))),
        }
        self.client.create_bucket().bucket(&self.bucket).send().await.map_err(|error| StorageError(describe(&error)))?;
        Ok(true)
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
        let delete = Delete::builder().set_objects(Some(objects)).build().map_err(|error| StorageError(describe(&error)))?;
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

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// Writes one object, with `metadata` as S3 object metadata (sanitised to ASCII first).
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str, metadata: &BTreeMap<String, String>) -> Result<(), StorageError> {
        let mut request = self.client.put_object().bucket(&self.bucket).key(key).content_type(content_type).body(ByteStream::from(bytes));
        for (name, value) in metadata {
            request = request.metadata(name, value);
        }
        request.send().await.map_err(|error| StorageError(describe(&error)))?;
        Ok(())
    }

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// Stores an image and its thumbnail under `tenants/<tenant_id>/`, like the Python
    /// `upload_image`: keys are random, so what is under one never changes; both objects
    /// carry the same `object-group-id` (and `tenant-id`) metadata so they can be linked
    /// without parsing keys. If the thumbnail can't be written the original is removed
    /// again, so a failed upload leaves nothing behind.
    pub async fn upload_image(
        &self,
        tenant_id: i32,
        original: Vec<u8>,
        media_type: &str,
        thumbnail: Vec<u8>,
        metadata: &[(&str, &str)],
    ) -> Result<StoredImages, StorageError> {
        let group_id = uuid::Uuid::new_v4().simple().to_string();
        let mut merged: BTreeMap<String, String> = metadata.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect();
        merged.insert("object-group-id".to_owned(), group_id.clone());
        merged.insert("tenant-id".to_owned(), tenant_id.to_string());
        let merged = sanitize_metadata(&merged);

        let extension = media_type.rsplit('/').next().unwrap_or_default().replace("jpeg", "jpg");
        let image_key = format!("tenants/{tenant_id}/originals/{group_id}.{extension}");
        let thumbnail_key = format!("tenants/{tenant_id}/thumbnails/{group_id}.jpg");

        self.put(&image_key, original, media_type, &merged).await?;
        if let Err(error) = self.put(&thumbnail_key, thumbnail, "image/jpeg", &merged).await {
            if let Err(cleanup) = self.delete(&[&image_key]).await {
                tracing::warn!("[storage] orphaned {image_key} after a failed thumbnail upload: {cleanup}");
            }
            return Err(error);
        }
        Ok(StoredImages { image_key, thumbnail_key })
    }

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// Tags the objects `recipe-id=<id>`, which unlike metadata can change without a
    /// re-upload. Never fatal, as in Python: the recipe row is already committed, so a
    /// failure is logged and the image is still served.
    pub async fn tag_with_recipe_id(&self, keys: &[&str], recipe_id: i32) {
        let tagging = match Tag::builder()
            .key("recipe-id")
            .value(recipe_id.to_string())
            .build()
            .and_then(|tag| Tagging::builder().tag_set(tag).build())
        {
            Ok(tagging) => tagging,
            Err(error) => {
                tracing::warn!("[storage] could not build the recipe-id tag: {error}");
                return;
            }
        };
        for key in keys {
            let result = self.client.put_object_tagging().bucket(&self.bucket).key(*key).tagging(tagging.clone()).send().await;
            if let Err(error) = result {
                tracing::warn!("[storage] failed to tag '{key}' with recipe-id={recipe_id}: {}", describe(&error));
            }
        }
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

/// S3 metadata travels in HTTP headers, so anything outside printable ASCII is dropped from
/// names and values (Python's `_sanitize_metadata`; it also lets a recipe title with an
/// accent or an emoji through without failing the upload). An entry whose name empties out
/// is dropped. Runs of spaces become one and the ends are trimmed: Neon Object Storage rejects
/// the request's signature otherwise (SignatureDoesNotMatch).
// ai: claude-sonnet-5-6 | 2026-12-30
fn sanitize_metadata(metadata: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let keep = |text: &str| -> String {
        let printable: String = text.chars().filter(|c| c.is_ascii_graphic() || *c == ' ').collect();
        printable.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
    };
    metadata.iter().map(|(name, value)| (keep(name), keep(value))).filter(|(name, _)| !name.is_empty()).collect()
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::sanitize_metadata;

    #[test]
    fn metadata_keeps_printable_ascii_only_and_drops_entries_with_no_name_left() {
        let metadata = BTreeMap::from([
            ("recipe-title".to_owned(), "Crème brûlée 🍮\r\n".to_owned()),
            ("café".to_owned(), "x".to_owned()),
            ("日本".to_owned(), "gone".to_owned()),
        ]);

        let cleaned = sanitize_metadata(&metadata);

        assert_eq!(cleaned["recipe-title"], "Crme brle");
        assert_eq!(cleaned["caf"], "x");
        assert_eq!(cleaned.len(), 2, "an entry with no name left is dropped");
    }

    // ai: claude-sonnet-5-6 | 2026-12-30
    #[test]
    fn metadata_has_no_leading_trailing_or_repeated_spaces() {
        let metadata = BTreeMap::from([("recipe-title".to_owned(), "  Ham  \u{1F356}   Smoky ".to_owned())]);

        assert_eq!(sanitize_metadata(&metadata)["recipe-title"], "Ham Smoky");
    }
}
