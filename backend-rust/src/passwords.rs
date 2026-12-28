//! Password hashing (argon2id) and the rules a new password must meet. Port of
//! `backend/app/services/passwords.py`.
//!
//! Hashes are PHC strings (`$argon2id$v=19$m=65536,t=3,p=4$...`), the format argon2-cffi
//! wrote, so every password already in the database keeps working in both backends.
//!
//! Hashing and checking take ~50-100 ms of CPU by design, so callers on the async runtime
//! use `hash`/`verify` (which move the work to a blocking thread), never the `*_blocking`
//! functions.

use std::sync::LazyLock;

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};

pub const MIN_PASSWORD_LENGTH: usize = 12;
pub const MAX_PASSWORD_LENGTH: usize = 256;

/// argon2-cffi's `PasswordHasher()` defaults (RFC 9106's low-memory profile): 64 MiB, 3
/// passes, 4 lanes, a 32-byte hash. Changing them makes `needs_rehash` report every old hash.
const MEMORY_KIB: u32 = 65_536;
const TIME_COST: u32 = 3;
const PARALLELISM: u32 = 4;
const HASH_LENGTH: usize = 32;
const SALT_LENGTH: usize = 16;

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why a new password was refused. The code is what the frontend shows text for
/// (`weak_password:<code>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeakPassword {
    TooShort,
    TooLong,
    SameAsEmail,
}

impl WeakPassword {
    pub fn code(self) -> &'static str {
        match self {
            Self::TooShort => "too_short",
            Self::TooLong => "too_long",
            Self::SameAsEmail => "same_as_email",
        }
    }
}

/// 12-256 characters and not the email address. No composition rules (NIST 800-63B).
pub fn validate_new(password: &str, email: &str) -> Result<(), WeakPassword> {
    let length = password.chars().count();
    if length < MIN_PASSWORD_LENGTH {
        return Err(WeakPassword::TooShort);
    }
    if length > MAX_PASSWORD_LENGTH {
        return Err(WeakPassword::TooLong);
    }
    if password.trim().to_lowercase() == email.trim().to_lowercase() {
        return Err(WeakPassword::SameAsEmail);
    }
    Ok(())
}

fn hasher() -> Argon2<'static> {
    let params = Params::new(MEMORY_KIB, TIME_COST, PARALLELISM, Some(HASH_LENGTH)).expect("argon2 parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Takes a few hundred milliseconds: hashed once, then reused to burn the same time for an
/// unknown address as for a wrong password.
static DUMMY_HASH: LazyLock<String> =
    LazyLock::new(|| hash_blocking("not-a-real-password-just-burning-time").expect("hash the dummy password"));

pub fn hash_blocking(password: &str) -> Result<String, argon2::password_hash::Error> {
    Ok(hasher().hash_password(password.as_bytes())?.to_string())
}

/// True only for a matching password. A corrupt or foreign hash in the table is refused too,
/// but leaves a trail in the log.
pub fn verify_blocking(stored_hash: &str, password: &str) -> bool {
    let parsed = match PasswordHash::new(stored_hash) {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::error!("Stored password hash could not be checked: {error}");
            return false;
        }
    };
    hasher().verify_password(password.as_bytes(), &parsed).is_ok()
}

/// Whether a stored hash used older parameters than today's, so a successful sign-in can
/// upgrade it. An unreadable hash reports false: it cannot be upgraded without the password.
pub fn needs_rehash(stored_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    let current = Params::new(MEMORY_KIB, TIME_COST, PARALLELISM, Some(HASH_LENGTH)).expect("argon2 parameters are valid");
    let same_parameters = Params::try_from(&parsed).is_ok_and(|params| params == current);
    let same_algorithm = parsed.algorithm == Algorithm::Argon2id.ident();
    let same_version = parsed.version == Some(Version::V0x13.into());
    let same_lengths = parsed.salt.as_ref().is_some_and(|salt| salt.len() == SALT_LENGTH)
        && parsed.hash.as_ref().is_some_and(|hash| hash.len() == HASH_LENGTH);
    !(same_algorithm && same_version && same_parameters && same_lengths)
}

pub async fn hash(password: &str) -> Result<String, argon2::password_hash::Error> {
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || hash_blocking(&password)).await.expect("hashing task panicked")
}

/// Checks `password` against `stored`, or against a dummy hash when there is none, so an
/// unknown address costs the same time as a wrong password. Never true without a stored hash.
pub async fn verify_or_burn_time(stored: Option<&str>, password: &str) -> bool {
    let password = password.to_owned();
    let stored = stored.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let ok = verify_blocking(stored.as_deref().unwrap_or(&DUMMY_HASH), &password);
        ok && stored.is_some()
    })
    .await
    .expect("password check task panicked")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_must_be_twelve_to_256_characters_and_not_the_email() {
        let email = "cook@example.com";

        assert_eq!(validate_new("short", email), Err(WeakPassword::TooShort));
        assert_eq!(validate_new("elevenchars", email), Err(WeakPassword::TooShort));
        assert_eq!(validate_new("twelve-chars", email), Ok(()));
        assert_eq!(validate_new(&"x".repeat(257), email), Err(WeakPassword::TooLong));
        assert_eq!(validate_new(&"x".repeat(256), email), Ok(()));
        assert_eq!(validate_new("  Cook@Example.com ", email), Err(WeakPassword::SameAsEmail));
        // Counted in characters, not bytes: twelve of these are 36 bytes.
        assert_eq!(validate_new(&"é".repeat(12), email), Ok(()));
        assert_eq!(validate_new(&"é".repeat(11), email), Err(WeakPassword::TooShort));
    }

    #[test]
    fn a_hash_verifies_only_its_own_password_and_is_not_reported_stale() {
        let stored = hash_blocking("correct horse battery").unwrap();

        assert!(stored.starts_with("$argon2id$v=19$m=65536,t=3,p=4$"), "{stored}");
        assert!(verify_blocking(&stored, "correct horse battery"));
        assert!(!verify_blocking(&stored, "Correct horse battery"));
        assert!(!needs_rehash(&stored));
        assert_ne!(stored, hash_blocking("correct horse battery").unwrap(), "each hash has its own salt");
    }

    #[test]
    fn a_hash_argon2_cffi_wrote_still_verifies() {
        // Real output of `argon2.PasswordHasher().hash("correct horse battery")` from the
        // Python backend's argon2-cffi: passwords already in the database look like this.
        let from_python = "$argon2id$v=19$m=65536,t=3,p=4$4/JtQWWZ0W3n2LwFOxeQBg$kPpExRmbvd2+yqL/ReVAFIogF/ZeyhIpLE9M788k30A";

        assert!(verify_blocking(from_python, "correct horse battery"));
        assert!(!verify_blocking(from_python, "Correct horse battery"));
        assert!(!needs_rehash(from_python), "argon2-cffi's defaults are the current parameters");
    }

    #[test]
    fn a_hash_this_module_wrote_verifies_in_argon2_cffi() {
        let stored = hash_blocking("correct horse battery").unwrap();
        let backend = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend");
        let Ok(output) = std::process::Command::new("uv")
            .args(["run", "--frozen", "python", "-c"])
            .arg("import sys; from argon2 import PasswordHasher; h = PasswordHasher(); print(h.verify(sys.argv[1], sys.argv[2]), h.check_needs_rehash(sys.argv[1]))")
            .arg(&stored)
            .arg("correct horse battery")
            .current_dir(backend)
            .output()
        else {
            eprintln!("skipped: uv is not on PATH");
            return;
        };

        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "True False", "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn weaker_parameters_or_garbage_are_handled() {
        let weaker = argon2::Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::new(8, 1, 1, Some(32)).unwrap())
            .hash_password(b"whatever whatever")
            .unwrap()
            .to_string();

        assert!(needs_rehash(&weaker), "cheaper parameters are upgraded at the next sign-in");
        assert!(verify_blocking(&weaker, "whatever whatever"), "but still verify");
        assert!(!needs_rehash("not a hash"));
        assert!(!verify_blocking("not a hash", "anything at all"));
        assert!(!verify_blocking("", ""));
    }

    #[tokio::test]
    async fn an_unknown_address_never_verifies_even_with_the_dummy_passwords_text() {
        assert!(!verify_or_burn_time(None, "not-a-real-password-just-burning-time").await);
        let stored = hash("a real password").await.unwrap();
        assert!(verify_or_burn_time(Some(&stored), "a real password").await);
        assert!(!verify_or_burn_time(Some(&stored), "another password").await);
    }
}
