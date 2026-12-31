/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-30
//! The process's environment variables laid over the nearest `.env` file. Held as a value,
//! rather than written back into the process, so nothing changes the environment while the
//! runtime's threads are reading it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = ".env";

#[derive(Debug)]
pub enum EnvironmentError {
    CurrentDirectory(std::io::Error),
    /// The file could not be read or parsed. The parser's own message quotes the line, which
    /// may hold a password, so it is deliberately not kept.
    UnreadableFile(PathBuf),
}

impl fmt::Display for EnvironmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentDirectory(error) => write!(formatter, "could not find the current directory: {error}"),
            Self::UnreadableFile(path) => {
                write!(formatter, "could not read {}. Quote any value that has spaces, and single-quote one that has a `$`", path.display())
            }
        }
    }
}

impl std::error::Error for EnvironmentError {}

/// No `Debug`: the values include credentials.
pub struct Environment {
    values: HashMap<String, OsString>,
    root: PathBuf,
}

impl Environment {
    /// The `.env` in the current directory or the nearest one above it, overridden by the
    /// process's variables. Having no file is normal (the containers have none).
    ///
    /// # Errors
    /// A `.env` that exists but cannot be read or parsed.
    pub fn load() -> Result<Self, EnvironmentError> {
        let current = std::env::current_dir().map_err(EnvironmentError::CurrentDirectory)?;
        let file = current.ancestors().map(|directory| directory.join(FILE_NAME)).find(|path| path.is_file());
        Self::new(file.as_deref(), &current, std::env::vars_os())
    }

    fn new(file: Option<&Path>, current: &Path, process: impl IntoIterator<Item = (OsString, OsString)>) -> Result<Self, EnvironmentError> {
        let mut values = HashMap::new();
        if let Some(path) = file {
            let unreadable = |_| EnvironmentError::UnreadableFile(path.to_owned());
            for entry in dotenvy::from_path_iter(path).map_err(unreadable)? {
                let (name, value) = entry.map_err(unreadable)?;
                values.insert(name, OsString::from(value));
            }
        }
        // A name that isn't unicode can't be one of ours.
        values.extend(process.into_iter().filter_map(|(name, value)| Some((name.into_string().ok()?, value))));
        let root = file.and_then(Path::parent).unwrap_or(current).to_owned();
        Ok(Self { values, root })
    }

    /// The variable's value, if it is set at all.
    pub fn get(&self, name: &str) -> Option<&std::ffi::OsStr> {
        self.values.get(name).map(OsString::as_os_str)
    }

    /// Where the `.env` file is, or the current directory without one. Default file paths
    /// are relative to it.
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let values = pairs.iter().map(|(name, value)| ((*name).to_owned(), OsString::from(value))).collect();
        Self { values, root: PathBuf::from("project") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `.env` with these contents in a directory of its own.
    fn file(name: &str, contents: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("rbx-env-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("directory");
        let path = directory.join(FILE_NAME);
        std::fs::write(&path, contents).expect("file");
        path
    }

    fn process(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(name, value)| (OsString::from(name), OsString::from(value))).collect()
    }

    #[test]
    fn the_process_overrides_the_file_even_with_an_empty_value() {
        let path = file("override", "# comment\nONLY_FILE=a\nBOTH=file\nEMPTIED=file\nQUOTED='p$w d'\n");

        let environment =
            Environment::new(Some(&path), Path::new("elsewhere"), process(&[("BOTH", "process"), ("EMPTIED", "")])).expect("readable");

        let value = |name: &str| environment.get(name).and_then(|value| value.to_str());
        assert_eq!(value("ONLY_FILE"), Some("a"));
        assert_eq!(value("BOTH"), Some("process"));
        assert_eq!(value("EMPTIED"), Some(""));
        assert_eq!(value("QUOTED"), Some("p$w d"));
        assert_eq!(value("UNSET"), None);
        assert_eq!(environment.root(), path.parent().expect("parent"));
    }

    #[test]
    fn without_a_file_the_root_is_the_current_directory() {
        let environment = Environment::new(None, Path::new("here"), process(&[("A", "1")])).expect("no file to read");

        assert_eq!(environment.root(), Path::new("here"));
    }

    #[test]
    fn a_bad_line_is_reported_without_quoting_it() {
        let path = file("bad", "PASSWORD=hunter2 with spaces\n");

        let message = Environment::new(Some(&path), Path::new("."), []).err().expect("unparseable").to_string();

        assert!(!message.contains("hunter2"), "{message}");
        assert!(message.contains(".env"), "{message}");
    }
}
