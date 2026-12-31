/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-30
//! `backup-images` and `restore-images`: every object in the image bucket copied to a folder
//! (`objects/<key>` plus a `manifest.json`), and back into any S3-compatible store. The layout
//! is the one the retired Python script wrote, so its backups still restore. Given the previous
//! backup, an unchanged object is hard-linked from it instead of downloaded again.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::config::{self, ConfigError, StorageConfig};
use crate::environment::Environment;
use crate::storage::{FullObject, ListedObject, Storage, StorageError};

const BACKUP: &str = "backup-images";
const RESTORE: &str = "restore-images";
const MANIFEST_FILE: &str = "manifest.json";
const OBJECTS_DIR: &str = "objects";

const USAGE: &str = "usage:
  recipe-api backup-images [--out DIR] [--previous DIR]
  recipe-api restore-images --manifest DIR --endpoint URL --access-key KEY --secret-key KEY \\
      --bucket NAME [--create-bucket]";

#[derive(Debug)]
pub enum BackupError {
    Usage(String),
    Config(ConfigError),
    Storage(StorageError),
    File(PathBuf, std::io::Error),
    Manifest(PathBuf, serde_json::Error),
    UnsafeKey(String),
    /// The output folder already holds something, which would end up mixed into the backup.
    NotEmpty(PathBuf),
    /// A file is not the size the manifest recorded.
    WrongSize(PathBuf),
}

impl fmt::Display for BackupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(problem) => write!(formatter, "{problem}\n{USAGE}"),
            Self::Config(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
            Self::File(path, error) => write!(formatter, "{}: {error}", path.display()),
            Self::Manifest(path, error) => write!(formatter, "{} is not a backup manifest: {error}", path.display()),
            Self::UnsafeKey(key) => write!(formatter, "refusing unsafe object key: {key:?}"),
            Self::NotEmpty(path) => write!(formatter, "{} is not empty; back up into a new folder", path.display()),
            Self::WrongSize(path) => write!(formatter, "{} is not the size the manifest records", path.display()),
        }
    }
}

impl std::error::Error for BackupError {}

impl From<ConfigError> for BackupError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<StorageError> for BackupError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    bucket: String,
    objects: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    key: String,
    content_type: String,
    metadata: BTreeMap<String, String>,
    tags: BTreeMap<String, String>,
    size: u64,
    /// The listing's version of the object; backups from before it was recorded have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

pub fn is_command(command: &str) -> bool {
    command == BACKUP || command == RESTORE
}

/// Runs one of the two commands with the arguments that followed its name.
///
/// # Errors
/// Bad arguments, an unreadable or unsafe backup folder, or a storage call that failed.
pub async fn run(environment: &Environment, command: &str, arguments: &[String]) -> Result<(), BackupError> {
    if command == BACKUP {
        let mut options = options(arguments, &["--out", "--previous"], &[])?;
        // Read from the app's own settings: the store being backed up is the one in use.
        let config = config::storage_config(environment)?;
        let out = match options.remove("--out") {
            Some(out) => PathBuf::from(out),
            None => {
                let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
                environment.root().join("backups").join("minio").join(format!("{}-{stamp}", config.bucket))
            }
        };
        let previous = options.remove("--previous").map(PathBuf::from);
        let done = backup(&Storage::new(&config), &config.bucket, &out, previous.as_deref()).await?;
        println!("{} object(s) backed up to {} ({} unchanged since the previous backup)", done.total, out.display(), done.reused);
    } else {
        // The target comes only from the command line, never the app's settings: restoring is
        // how images reach a different store.
        let mut options =
            options(arguments, &["--manifest", "--endpoint", "--access-key", "--secret-key", "--bucket"], &["--create-bucket"])?;
        let create = options.remove("--create-bucket").is_some();
        let mut required = |name: &str| options.remove(name).ok_or_else(|| BackupError::Usage(format!("{name} is required")));
        let manifest = PathBuf::from(required("--manifest")?);
        let config = StorageConfig {
            endpoint: required("--endpoint")?,
            access_key: required("--access-key")?,
            secret_key: required("--secret-key")?,
            bucket: required("--bucket")?,
        };
        let storage = Storage::new(&config);
        if create && storage.create_bucket_if_missing().await? {
            println!("created bucket {:?}", config.bucket);
        }
        let count = restore(&storage, &manifest).await?;
        println!("{count} object(s) restored to {:?} at {}", config.bucket, config.endpoint);
    }
    Ok(())
}

/// `--name value` pairs and bare switches. An error never repeats an argument, since one may
/// be a key.
fn options(arguments: &[String], valued: &[&str], switches: &[&str]) -> Result<BTreeMap<String, String>, BackupError> {
    let mut found = BTreeMap::new();
    let mut rest = arguments.iter();
    while let Some(name) = rest.next() {
        let value = if switches.contains(&name.as_str()) {
            String::new()
        } else if valued.contains(&name.as_str()) {
            rest.next().ok_or_else(|| BackupError::Usage(format!("{name} needs a value")))?.clone()
        } else {
            return Err(BackupError::Usage("unrecognised argument".to_owned()));
        };
        found.insert(name.clone(), value);
    }
    Ok(found)
}

/// Where `key`'s bytes live under `objects`. A key is data from the store or from a manifest,
/// not a trusted path, so every part of it must be an ordinary file name.
fn object_path(objects: &Path, key: &str) -> Result<PathBuf, BackupError> {
    let mut path = objects.to_owned();
    for part in key.split('/') {
        let mut components = Path::new(part).components();
        let ordinary = matches!((components.next(), components.next()), (Some(Component::Normal(name)), None) if name == part);
        // `:` names a drive or a hidden stream on Windows.
        if !ordinary || part.contains(':') {
            return Err(BackupError::UnsafeKey(key.to_owned()));
        }
        path.push(part);
    }
    Ok(path)
}

#[derive(Debug, PartialEq)]
struct BackedUp {
    total: usize,
    reused: usize,
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// The backup in `directory`, by key. One that can't be read only costs a full download, so it
/// is reported rather than stopping every backup after it.
async fn previous_entries(directory: &Path) -> BTreeMap<String, Entry> {
    let path = directory.join(MANIFEST_FILE);
    let manifest = match tokio::fs::read(&path).await {
        Ok(json) => serde_json::from_slice::<Manifest>(&json).map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    match manifest {
        Ok(manifest) => manifest.objects.into_iter().map(|entry| (entry.key.clone(), entry)).collect(),
        Err(problem) => {
            eprintln!("not reusing the previous backup: {}: {problem}", path.display());
            BTreeMap::new()
        }
    }
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// Puts the previous backup's copy of `listed` at `path`, if the object hasn't changed since and
/// that file is intact. A hard link, so an image takes its space once however many backups hold
/// it; a copy where the filesystem can't link.
async fn reuse(previous: &Path, entry: &Entry, listed: &ListedObject, path: &Path) -> Result<bool, BackupError> {
    if listed.version.is_none() || entry.version != listed.version || entry.size != listed.size {
        return Ok(false);
    }
    let source = object_path(&previous.join(OBJECTS_DIR), &listed.key)?;
    match tokio::fs::symlink_metadata(&source).await {
        Ok(found) if found.is_file() && found.len() == entry.size => {}
        _ => return Ok(false),
    }
    // Both refuse an existing file, as `create_new` does for a download.
    if tokio::fs::hard_link(&source, path).await.is_err() {
        if tokio::fs::try_exists(path).await.map_err(|error| BackupError::File(path.to_owned(), error))? {
            return Err(BackupError::File(path.to_owned(), std::io::ErrorKind::AlreadyExists.into()));
        }
        tokio::fs::copy(&source, path).await.map_err(|error| BackupError::File(path.to_owned(), error))?;
    }
    Ok(true)
}

/// Writes every object into `out`, which must be new or empty, taking unchanged ones from the
/// backup in `previous`. The manifest is written last, so an interrupted backup has none.
async fn backup(storage: &Storage, bucket: &str, out: &Path, previous: Option<&Path>) -> Result<BackedUp, BackupError> {
    let failed = |path: &Path, error| BackupError::File(path.to_owned(), error);
    let objects = out.join(OBJECTS_DIR);
    let listing = storage.list().await?;

    tokio::fs::create_dir_all(out).await.map_err(|error| failed(out, error))?;
    let mut existing = tokio::fs::read_dir(out).await.map_err(|error| failed(out, error))?;
    if existing.next_entry().await.map_err(|error| failed(out, error))?.is_some() {
        return Err(BackupError::NotEmpty(out.to_owned()));
    }
    tokio::fs::create_dir(&objects).await.map_err(|error| failed(&objects, error))?;

    let mut earlier = match previous {
        Some(directory) => previous_entries(directory).await,
        None => BTreeMap::new(),
    };
    let mut entries = Vec::with_capacity(listing.len());
    let mut reused = 0;
    for listed in listing {
        let path = object_path(&objects, &listed.key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| failed(parent, error))?;
        }
        if let Some(directory) = previous
            && let Some(mut entry) = earlier.remove(&listed.key)
            && reuse(directory, &entry, &listed, &path).await?
        {
            // Tagging doesn't change the version, and an image is tagged just after its upload.
            if entry.tags.is_empty() {
                entry.tags = storage.tags(&listed.key).await?;
            }
            reused += 1;
            entries.push(entry);
            continue;
        }
        let object = storage.get_full(&listed.key).await?;
        // `create_new`: two keys the filesystem treats as one name must not overwrite each other.
        let mut file =
            tokio::fs::OpenOptions::new().write(true).create_new(true).open(&path).await.map_err(|error| failed(&path, error))?;
        file.write_all(&object.content).await.map_err(|error| failed(&path, error))?;
        file.flush().await.map_err(|error| failed(&path, error))?;
        println!("backed up {} ({} bytes)", listed.key, object.content.len());
        entries.push(Entry {
            key: listed.key,
            content_type: object.content_type,
            metadata: object.metadata,
            tags: object.tags,
            size: object.content.len() as u64,
            version: listed.version,
        });
    }

    let manifest_path = out.join(MANIFEST_FILE);
    let manifest = Manifest { bucket: bucket.to_owned(), objects: entries };
    let json = serde_json::to_vec_pretty(&manifest).map_err(|error| BackupError::Manifest(manifest_path.clone(), error))?;
    tokio::fs::write(&manifest_path, json).await.map_err(|error| failed(&manifest_path, error))?;
    Ok(BackedUp { total: manifest.objects.len(), reused })
}

/// Uploads everything the manifest in `directory` lists. The whole manifest is checked against
/// the files first, so a damaged or unsafe backup uploads nothing.
async fn restore(storage: &Storage, directory: &Path) -> Result<usize, BackupError> {
    let failed = |path: &Path, error| BackupError::File(path.to_owned(), error);
    let manifest_path = directory.join(MANIFEST_FILE);
    let json = tokio::fs::read(&manifest_path).await.map_err(|error| failed(&manifest_path, error))?;
    let manifest: Manifest = serde_json::from_slice(&json).map_err(|error| BackupError::Manifest(manifest_path.clone(), error))?;

    let objects = directory.join(OBJECTS_DIR);
    let mut files = Vec::with_capacity(manifest.objects.len());
    if !manifest.objects.is_empty() {
        let root = tokio::fs::canonicalize(&objects).await.map_err(|error| failed(&objects, error))?;
        for entry in manifest.objects {
            let path = object_path(&objects, &entry.key)?;
            let real = tokio::fs::canonicalize(&path).await.map_err(|error| failed(&path, error))?;
            // A link inside the folder must not lead a restore to upload some other file.
            if !real.starts_with(&root) {
                return Err(BackupError::UnsafeKey(entry.key));
            }
            if tokio::fs::metadata(&real).await.map_err(|error| failed(&path, error))?.len() != entry.size {
                return Err(BackupError::WrongSize(path));
            }
            files.push((path, entry));
        }
    }

    let count = files.len();
    for (path, entry) in files {
        let content = tokio::fs::read(&path).await.map_err(|error| failed(&path, error))?;
        let object = FullObject { content, content_type: entry.content_type, metadata: entry.metadata, tags: entry.tags };
        storage.put_full(&entry.key, object).await?;
        println!("restored {} ({} bytes)", entry.key, entry.size);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestStorage;

    /// An empty directory of this test's own.
    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rbx-backup-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("directory");
        path
    }

    /// The backup the Python script wrote of a two-object bucket.
    fn python_backup() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/test_fixtures/python_backup")
    }

    #[test]
    fn a_key_maps_to_a_file_only_if_every_part_is_an_ordinary_name() {
        let objects = Path::new("objects");

        let path = object_path(objects, "tenants/1/originals/a.jpg").expect("ordinary key");
        assert_eq!(path, objects.join("tenants").join("1").join("originals").join("a.jpg"));
        for key in ["", "../x", "a/../../x", "a/./b", "a//b", "a/", "/etc/passwd", "C:/x", "C:x", "a:stream"] {
            assert!(matches!(object_path(objects, key), Err(BackupError::UnsafeKey(_))), "{key:?}");
        }
        // Only Windows reads a backslash as a separator; elsewhere it is part of a name.
        assert_eq!(object_path(objects, r"..\x").is_err(), cfg!(windows));
    }

    #[test]
    fn arguments_are_pairs_and_switches_and_errors_do_not_repeat_them() {
        let arguments = |list: &[&str]| list.iter().map(|one| (*one).to_owned()).collect::<Vec<_>>();

        let found = options(&arguments(&["--create-bucket", "--bucket", "-b"]), &["--bucket"], &["--create-bucket"]).expect("valid");
        assert_eq!(found["--bucket"], "-b");
        assert!(found.contains_key("--create-bucket"));
        for bad in [&["--bucket"][..], &["--secret-key=hunter2"][..]] {
            let message = options(&arguments(bad), &["--bucket"], &[]).expect_err("invalid").to_string();
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_MINIO_* (the local dev MinIO)"]
    async fn a_backup_restores_bytes_content_type_metadata_and_tags() {
        let source = TestStorage::fresh().await;
        let target = TestStorage::fresh().await;
        let original = FullObject {
            content: vec![0, 1, 2, 255, b'\r', b'\n'],
            content_type: "image/png".to_owned(),
            metadata: BTreeMap::from([("recipe-title".to_owned(), "Ham and Beans".to_owned())]),
            tags: BTreeMap::from([("recipe-id".to_owned(), "7".to_owned())]),
        };
        source.storage.put_full("tenants/1/originals/a.png", original).await.expect("seed");
        source.put("plain.bin", b"", "application/octet-stream").await;
        let out = directory("round-trip");

        assert_eq!(backup(&source.storage, source.storage.bucket(), &out, None).await.expect("backup").total, 2);
        assert_eq!(restore(&target.storage, &out).await.expect("restore"), 2);

        let restored = target.storage.get_full("tenants/1/originals/a.png").await.expect("restored");
        assert_eq!(restored.content, [0, 1, 2, 255, b'\r', b'\n']);
        assert_eq!(restored.content_type, "image/png");
        assert_eq!(restored.metadata["recipe-title"], "Ham and Beans");
        assert_eq!(restored.tags["recipe-id"], "7");
        assert!(target.storage.get_full("plain.bin").await.expect("restored").tags.is_empty());
        let again = backup(&source.storage, source.storage.bucket(), &out, None).await;
        assert!(matches!(again, Err(BackupError::NotEmpty(_))), "a used folder is refused");

        source.cleanup().await;
        target.cleanup().await;
    }

    // ai: claude-sonnet-5-6 | 2026-12-31
    #[tokio::test]
    #[ignore = "needs TEST_MINIO_* (the local dev MinIO)"]
    async fn a_second_backup_downloads_only_what_changed() {
        let source = TestStorage::fresh().await;
        let target = TestStorage::fresh().await;
        source.put("a/same", b"one", "text/plain").await;
        source.put("a/rewritten", b"old", "text/plain").await;
        source.put("a/damaged", b"whole", "text/plain").await;
        let bucket = source.storage.bucket();
        let (first, second) = (directory("first"), directory("second"));
        backup(&source.storage, bucket, &first, None).await.expect("first");
        // Same length, different bytes: finding them in the next backup shows nothing was fetched.
        std::fs::write(first.join(OBJECTS_DIR).join("a").join("same"), "ONE").expect("mark");
        std::fs::write(first.join(OBJECTS_DIR).join("a").join("damaged"), "cut").expect("damage");
        source.put("a/rewritten", b"new", "text/plain").await;
        source.put("a/added", b"more", "text/plain").await;
        source.storage.tag_with_recipe_id(&["a/same"], 7).await;

        let done = backup(&source.storage, bucket, &second, Some(&first)).await.expect("second");

        assert_eq!(done, BackedUp { total: 4, reused: 1 });
        let read = |name: &str| std::fs::read_to_string(second.join(OBJECTS_DIR).join("a").join(name)).expect("file");
        assert_eq!([read("same"), read("rewritten"), read("damaged"), read("added")], ["ONE", "new", "whole", "more"]);
        std::fs::remove_dir_all(&first).expect("prune");
        assert_eq!(restore(&target.storage, &second).await.expect("restore"), 4);
        assert_eq!(target.storage.get_full("a/same").await.expect("restored").tags["recipe-id"], "7");
        let unreadable = backup(&source.storage, bucket, &directory("third"), Some(&first)).await.expect("third");
        assert_eq!(unreadable, BackedUp { total: 4, reused: 0 });

        source.cleanup().await;
        target.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_MINIO_* (the local dev MinIO)"]
    async fn a_backup_written_by_the_python_script_restores() {
        let target = TestStorage::fresh().await;

        assert_eq!(restore(&target.storage, &python_backup()).await.expect("restore"), 2);

        let image = target.storage.get_full("tenants/1/originals/python.png").await.expect("restored");
        let file = std::fs::read(python_backup().join("objects/tenants/1/originals/python.png")).expect("fixture");
        assert_eq!(image.content, file);
        assert_eq!(image.content_type, "image/png");
        assert_eq!(image.metadata["recipe-title"], "Ham Smoky", "repeated spaces are collapsed");
        assert_eq!(image.metadata["tenant-id"], "1");
        assert_eq!(image.tags["recipe-id"], "7");

        target.cleanup().await;
    }

    #[tokio::test]
    #[ignore = "needs TEST_MINIO_* (the local dev MinIO)"]
    async fn an_unsafe_key_or_a_short_file_uploads_nothing() {
        let target = TestStorage::fresh().await;
        let directory = directory("refused");
        std::fs::create_dir_all(directory.join(OBJECTS_DIR)).expect("objects");
        std::fs::write(directory.join(OBJECTS_DIR).join("good"), "abc").expect("object");
        std::fs::write(directory.join("outside"), "abc").expect("file");
        let manifest = |second: &str, size: u64| {
            let entry = |key: &str, size: u64| serde_json::json!({"key": key, "content_type": "text/plain", "metadata": {}, "tags": {}, "size": size});
            let json = serde_json::json!({"bucket": "b", "objects": [entry("good", 3), entry(second, size)]});
            std::fs::write(directory.join(MANIFEST_FILE), json.to_string()).expect("manifest");
        };

        manifest("../outside", 3);
        assert!(matches!(restore(&target.storage, &directory).await, Err(BackupError::UnsafeKey(_))));
        manifest("good", 4);
        assert!(matches!(restore(&target.storage, &directory).await, Err(BackupError::WrongSize(_))));
        assert!(target.keys().await.is_empty());

        target.cleanup().await;
    }
}
