//! WebAuthn registration and assertion checks, for passkeys. Replaces `py_webauthn`.
//!
//! Written against the specification (W3C WebAuthn level 2, §7.1 and §7.2) rather than
//! pulling in a framework, because the passkeys already in the database were stored by
//! py_webauthn: the credential id, the public key as raw COSE CBOR bytes, and a sign count.
//! A framework with its own storage format could not read them. The tests check this module
//! against py_webauthn itself, in both directions, for every algorithm it offers.
//!
//! Decisions that mirror the Python service (`PasskeyService`): attestation is "none" (the
//! attestation statement is not verified, since which authenticator made a key doesn't matter
//! here), user presence is required and user verification is not, and the algorithms are
//! EdDSA (-8), ES256 (-7) and RS256 (-257).

use std::fmt;
use std::io::Cursor;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::value::Value as Cbor;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const ALG_EDDSA: i64 = -8;
pub const ALG_ES256: i64 = -7;
pub const ALG_RS256: i64 = -257;

const FLAG_USER_PRESENT: u8 = 0x01;
const FLAG_BACKED_UP: u8 = 0x10;
const FLAG_ATTESTED_CREDENTIAL: u8 = 0x40;

/// Why a ceremony didn't verify. The reason goes to the log; the client only learns that it failed.
#[derive(Debug, PartialEq, Eq)]
pub struct Invalid(pub String);

impl fmt::Display for Invalid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn invalid<T>(why: &str) -> Result<T, Invalid> {
    Err(Invalid(why.to_owned()))
}

/// base64url, with or without padding (browsers send none; be liberal in what is read).
pub fn b64url_decode(text: &str) -> Result<Vec<u8>, Invalid> {
    URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .map_err(|_| Invalid("not valid base64url".to_owned()))
}

pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// What the ceremony is being checked against: this site.
#[derive(Clone, Copy)]
pub struct Relying<'a> {
    pub rp_id: &'a str,
    pub origin: &'a str,
}

/// A string field of the JSON the browser sent, found by path.
fn text_at<'a>(value: &'a Value, path: &[&str]) -> Result<&'a str, Invalid> {
    let mut current = value;
    for key in path {
        current = current.get(*key).ok_or_else(|| Invalid(format!("missing {}", path.join("."))))?;
    }
    current.as_str().ok_or_else(|| Invalid(format!("{} is not a string", path.join("."))))
}

/// §7.1 steps 7-11 / §7.2 steps 11-15: the client data says this ceremony, for this
/// challenge, on this origin. Returns the SHA-256 of the raw client data JSON.
fn check_client_data(credential: &Value, expected_type: &str, challenge: &[u8], relying: Relying<'_>) -> Result<[u8; 32], Invalid> {
    let raw = b64url_decode(text_at(credential, &["response", "clientDataJSON"])?)?;
    let client_data: Value = serde_json::from_slice(&raw).map_err(|_| Invalid("clientDataJSON is not JSON".to_owned()))?;
    if text_at(&client_data, &["type"])? != expected_type {
        return invalid("wrong ceremony type");
    }
    if b64url_decode(text_at(&client_data, &["challenge"])?)? != challenge {
        return invalid("the challenge does not match");
    }
    if text_at(&client_data, &["origin"])? != relying.origin {
        return invalid("unexpected origin");
    }
    Ok(Sha256::digest(&raw).into())
}

struct AuthData<'a> {
    rp_id_hash: &'a [u8],
    flags: u8,
    sign_count: u32,
    rest: &'a [u8],
}

fn parse_auth_data(bytes: &[u8]) -> Result<AuthData<'_>, Invalid> {
    if bytes.len() < 37 {
        return invalid("authenticator data is too short");
    }
    Ok(AuthData {
        rp_id_hash: &bytes[..32],
        flags: bytes[32],
        sign_count: u32::from_be_bytes([bytes[33], bytes[34], bytes[35], bytes[36]]),
        rest: &bytes[37..],
    })
}

fn check_auth_data(auth: &AuthData<'_>, relying: Relying<'_>) -> Result<(), Invalid> {
    if auth.rp_id_hash != Sha256::digest(relying.rp_id.as_bytes()).as_slice() {
        return invalid("the relying party id hash does not match");
    }
    if auth.flags & FLAG_USER_PRESENT == 0 {
        return invalid("user presence was not confirmed");
    }
    Ok(())
}

/// A passkey as it is stored.
#[derive(Debug, PartialEq, Eq)]
pub struct NewCredential {
    pub credential_id: Vec<u8>,
    /// The COSE key, as the CBOR bytes the authenticator produced.
    pub public_key: Vec<u8>,
    pub sign_count: u32,
    pub backed_up: bool,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// §7.1: verifies what `navigator.credentials.create()` returned.
pub fn verify_registration(credential: &Value, challenge: &[u8], relying: Relying<'_>) -> Result<NewCredential, Invalid> {
    if text_at(credential, &["type"])? != "public-key" {
        return invalid("not a public-key credential");
    }
    check_client_data(credential, "webauthn.create", challenge, relying)?;

    let attestation = b64url_decode(text_at(credential, &["response", "attestationObject"])?)?;
    let object: Cbor = ciborium::from_reader(attestation.as_slice()).map_err(|_| Invalid("attestationObject is not CBOR".to_owned()))?;
    let Cbor::Map(entries) = object else {
        return invalid("attestationObject is not a map");
    };
    let auth_bytes = entries
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (Cbor::Text(name), Cbor::Bytes(bytes)) if name == "authData" => Some(bytes.as_slice()),
            _ => None,
        })
        .ok_or_else(|| Invalid("attestationObject has no authData".to_owned()))?;
    let auth = parse_auth_data(auth_bytes)?;
    check_auth_data(&auth, relying)?;
    if auth.flags & FLAG_ATTESTED_CREDENTIAL == 0 {
        return invalid("no credential data was attested");
    }

    // aaguid (16), credential id length (2), the id, then the COSE key as one CBOR item.
    let rest = auth.rest;
    if rest.len() < 18 {
        return invalid("attested credential data is too short");
    }
    let id_length = usize::from(u16::from_be_bytes([rest[16], rest[17]]));
    let after_id = 18 + id_length;
    if rest.len() < after_id {
        return invalid("the credential id is cut short");
    }
    let credential_id = rest[18..after_id].to_vec();
    let mut cursor = Cursor::new(&rest[after_id..]);
    let cose: Cbor = ciborium::from_reader(&mut cursor).map_err(|_| Invalid("the public key is not CBOR".to_owned()))?;
    let key_length = usize::try_from(cursor.position()).expect("a slice's length fits in usize");
    let public_key = rest[after_id..after_id + key_length].to_vec();
    // Reject a key that can't verify anything later, now rather than at the first sign-in.
    PublicKey::from_cose(&cose)?;

    // The id the browser reports must be the one the authenticator attested.
    if b64url_decode(text_at(credential, &["rawId"])?)? != credential_id {
        return invalid("rawId is not the attested credential id");
    }
    Ok(NewCredential { credential_id, public_key, sign_count: auth.sign_count, backed_up: auth.flags & FLAG_BACKED_UP != 0 })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Assertion {
    pub new_sign_count: u32,
    pub backed_up: bool,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// §7.2: verifies what `navigator.credentials.get()` returned, against the stored public key.
/// A signature counter that did not go up is refused too (a possible cloned authenticator),
/// unless both are zero, which authenticators that don't count report.
pub fn verify_authentication(
    credential: &Value,
    challenge: &[u8],
    relying: Relying<'_>,
    public_key: &[u8],
    current_sign_count: i64,
) -> Result<Assertion, Invalid> {
    if text_at(credential, &["type"])? != "public-key" {
        return invalid("not a public-key credential");
    }
    let client_data_hash = check_client_data(credential, "webauthn.get", challenge, relying)?;
    let auth_bytes = b64url_decode(text_at(credential, &["response", "authenticatorData"])?)?;
    let auth = parse_auth_data(&auth_bytes)?;
    check_auth_data(&auth, relying)?;

    let cose: Cbor = ciborium::from_reader(public_key).map_err(|_| Invalid("the stored public key is not CBOR".to_owned()))?;
    let signature = b64url_decode(text_at(credential, &["response", "signature"])?)?;
    let mut signed = auth_bytes.clone();
    signed.extend_from_slice(&client_data_hash);
    PublicKey::from_cose(&cose)?.verify(&signed, &signature)?;

    if !counter_advanced(auth.sign_count, current_sign_count) {
        return Err(Invalid(format!(
            "the signature counter went from {current_sign_count} to {}: a possible cloned authenticator",
            auth.sign_count
        )));
    }
    Ok(Assertion { new_sign_count: auth.sign_count, backed_up: auth.flags & FLAG_BACKED_UP != 0 })
}

/// The signature-counter rule (§7.2 step 21): it must go up, unless both are zero, which is
/// what authenticators that don't count report.
fn counter_advanced(new: u32, current: i64) -> bool {
    !((new > 0 || current > 0) && i64::from(new) <= current)
}

// ── COSE public keys ──────────────────────────────────────────────────────────

enum PublicKey {
    Es256(p256::ecdsa::VerifyingKey),
    EdDsa(ed25519_dalek::VerifyingKey),
    Rs256(rsa::pkcs1v15::VerifyingKey<Sha256>),
}

/// An entry of a COSE_Key map, by its integer label.
fn label(entries: &[(Cbor, Cbor)], wanted: i64) -> Option<&Cbor> {
    entries.iter().find_map(|(key, value)| match key {
        Cbor::Integer(number) if i64::try_from(*number).ok() == Some(wanted) => Some(value),
        _ => None,
    })
}

fn integer(value: Option<&Cbor>) -> Option<i64> {
    match value {
        Some(Cbor::Integer(number)) => i64::try_from(*number).ok(),
        _ => None,
    }
}

fn bytes(value: Option<&Cbor>) -> Option<&[u8]> {
    match value {
        Some(Cbor::Bytes(bytes)) => Some(bytes),
        _ => None,
    }
}

impl PublicKey {
    /// RFC 9052 §7 COSE_Key: 1 kty, 3 alg, then -1.. the key's own parameters.
    fn from_cose(cose: &Cbor) -> Result<Self, Invalid> {
        let Cbor::Map(entries) = cose else {
            return invalid("the public key is not a COSE map");
        };
        let missing = || Invalid("the COSE key is missing a parameter".to_owned());
        match integer(label(entries, 3)).ok_or_else(missing)? {
            ALG_ES256 => {
                // kty 2 (EC2), crv 1 (P-256), x and y.
                if integer(label(entries, 1)) != Some(2) || integer(label(entries, -1)) != Some(1) {
                    return invalid("not a P-256 key");
                }
                let (x, y) = (bytes(label(entries, -2)).ok_or_else(missing)?, bytes(label(entries, -3)).ok_or_else(missing)?);
                if x.len() != 32 || y.len() != 32 {
                    return invalid("a P-256 coordinate is not 32 bytes");
                }
                let mut sec1 = vec![0x04];
                sec1.extend_from_slice(x);
                sec1.extend_from_slice(y);
                p256::ecdsa::VerifyingKey::from_sec1_bytes(&sec1)
                    .map(Self::Es256)
                    .map_err(|_| Invalid("not a point on the P-256 curve".to_owned()))
            }
            ALG_EDDSA => {
                // kty 1 (OKP), crv 6 (Ed25519), x.
                if integer(label(entries, 1)) != Some(1) || integer(label(entries, -1)) != Some(6) {
                    return invalid("not an Ed25519 key");
                }
                let x: [u8; 32] = bytes(label(entries, -2))
                    .ok_or_else(missing)?
                    .try_into()
                    .map_err(|_| Invalid("an Ed25519 key is not 32 bytes".to_owned()))?;
                ed25519_dalek::VerifyingKey::from_bytes(&x)
                    .map(Self::EdDsa)
                    .map_err(|_| Invalid("not a valid Ed25519 key".to_owned()))
            }
            ALG_RS256 => {
                // kty 3 (RSA), n and e.
                if integer(label(entries, 1)) != Some(3) {
                    return invalid("not an RSA key");
                }
                let n = rsa::BoxedUint::from_be_slice_vartime(bytes(label(entries, -1)).ok_or_else(missing)?);
                let e = rsa::BoxedUint::from_be_slice_vartime(bytes(label(entries, -2)).ok_or_else(missing)?);
                let key = rsa::PublicKey::new(n, e).map_err(|_| Invalid("not a valid RSA key".to_owned()))?;
                Ok(Self::Rs256(rsa::pkcs1v15::VerifyingKey::new(key)))
            }
            other => Err(Invalid(format!("unsupported key algorithm {other}"))),
        }
    }

    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Invalid> {
        let bad = || Invalid("the signature does not verify".to_owned());
        match self {
            Self::Es256(key) => {
                use p256::ecdsa::signature::Verifier;
                let signature = p256::ecdsa::Signature::from_der(signature).map_err(|_| bad())?;
                key.verify(message, &signature).map_err(|_| bad())
            }
            Self::EdDsa(key) => {
                use ed25519_dalek::Verifier;
                let signature = ed25519_dalek::Signature::from_slice(signature).map_err(|_| bad())?;
                key.verify(message, &signature).map_err(|_| bad())
            }
            Self::Rs256(key) => {
                use rsa::signature::Verifier;
                let signature = rsa::pkcs1v15::Signature::try_from(signature).map_err(|_| bad())?;
                key.verify(message, &signature).map_err(|_| bad())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const RP: &str = "recipe-box.localhost";
    const ORIGIN: &str = "http://recipe-box.localhost";
    const REGISTER_CHALLENGE: &[u8] = b"a registration challenge";
    const LOGIN_CHALLENGE: &[u8] = b"a sign-in challenge";

    fn relying() -> Relying<'static> {
        Relying { rp_id: RP, origin: ORIGIN }
    }

    struct Made {
        registration: Value,
        assertion: Value,
        public_key: Vec<u8>,
        credential_id: Vec<u8>,
    }

    /// What py_webauthn-validated software authenticators make, for each algorithm.
    fn made_by_python(alg: &str, sign_count: u32) -> Option<Made> {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/test_fixtures/software_authenticator.py");
        let backend = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend");
        let output = std::process::Command::new("uv")
            .args(["run", "--frozen", "python"])
            .arg(script)
            .args([alg, RP, ORIGIN, &b64url_encode(REGISTER_CHALLENGE), &b64url_encode(LOGIN_CHALLENGE), &sign_count.to_string()])
            .current_dir(backend)
            .output()
            .ok()?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let made: Value = serde_json::from_slice(&output.stdout).expect("the authenticator prints JSON");
        Some(Made {
            registration: made["registration"].clone(),
            assertion: made["assertion"].clone(),
            public_key: b64url_decode(made["public_key"].as_str().unwrap()).unwrap(),
            credential_id: b64url_decode(made["credential_id"].as_str().unwrap()).unwrap(),
        })
    }

    #[test]
    fn what_py_webauthn_accepts_this_accepts_for_every_algorithm_it_offers() {
        for alg in ["es256", "eddsa", "rs256"] {
            let Some(made) = made_by_python(alg, 5) else {
                eprintln!("skipped: uv is not on PATH");
                return;
            };

            let registered = verify_registration(&made.registration, REGISTER_CHALLENGE, relying()).unwrap_or_else(|why| panic!("{alg}: {why}"));
            assert_eq!(registered.credential_id, made.credential_id, "{alg}");
            assert_eq!(registered.public_key, made.public_key, "{alg}: the stored key is the authenticator's COSE bytes");
            assert_eq!((registered.sign_count, registered.backed_up), (5, true), "{alg}");

            let assertion = verify_authentication(&made.assertion, LOGIN_CHALLENGE, relying(), &registered.public_key, 5)
                .unwrap_or_else(|why| panic!("{alg}: {why}"));
            assert_eq!(assertion, Assertion { new_sign_count: 6, backed_up: true }, "{alg}");
        }
    }

    #[test]
    fn every_way_of_getting_it_wrong_is_refused() {
        let Some(made) = made_by_python("es256", 0) else {
            eprintln!("skipped: uv is not on PATH");
            return;
        };
        let verify = |assertion: &Value, challenge: &[u8], relying: Relying<'_>, count: i64| {
            verify_authentication(assertion, challenge, relying, &made.public_key, count)
        };
        let tweak = |path: [&str; 2], change: &dyn Fn(Vec<u8>) -> Vec<u8>| {
            let mut assertion = made.assertion.clone();
            let original = b64url_decode(assertion[path[0]][path[1]].as_str().unwrap()).unwrap();
            assertion[path[0]][path[1]] = json!(b64url_encode(&change(original)));
            assertion
        };

        assert!(verify(&made.assertion, LOGIN_CHALLENGE, relying(), 0).is_ok());
        assert!(verify(&made.assertion, b"another challenge", relying(), 0).is_err(), "wrong challenge");
        assert!(verify(&made.assertion, LOGIN_CHALLENGE, Relying { rp_id: "evil.example", origin: ORIGIN }, 0).is_err(), "wrong relying party");
        assert!(verify(&made.assertion, LOGIN_CHALLENGE, Relying { rp_id: RP, origin: "http://evil.example" }, 0).is_err(), "wrong origin");
        assert!(verify(&made.assertion, LOGIN_CHALLENGE, relying(), 1).is_err(), "a counter that didn't go up");
        assert!(verify(&made.assertion, LOGIN_CHALLENGE, relying(), 7).is_err(), "a counter that went down");
        let flipped = tweak(["response", "signature"], &|mut bytes| {
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            bytes
        });
        assert!(verify(&flipped, LOGIN_CHALLENGE, relying(), 0).is_err(), "a changed signature");
        let no_presence = tweak(["response", "authenticatorData"], &|mut bytes| {
            bytes[32] &= !FLAG_USER_PRESENT;
            bytes
        });
        assert!(verify(&no_presence, LOGIN_CHALLENGE, relying(), 0).is_err(), "user presence not confirmed");
        let mut as_registration = made.assertion.clone();
        as_registration["response"]["clientDataJSON"] = made.registration["response"]["clientDataJSON"].clone();
        assert!(verify(&as_registration, LOGIN_CHALLENGE, relying(), 0).is_err(), "a registration's client data can't stand in");
        let mut other_key = made_by_python("es256", 0).unwrap().public_key;
        assert!(verify_authentication(&made.assertion, LOGIN_CHALLENGE, relying(), &other_key, 0).is_err(), "someone else's key");
        other_key.truncate(5);
        assert!(verify_authentication(&made.assertion, LOGIN_CHALLENGE, relying(), &other_key, 0).is_err(), "a corrupt stored key");
        assert!(verify_authentication(&json!({}), LOGIN_CHALLENGE, relying(), &made.public_key, 0).is_err());
    }

    #[test]
    fn the_counter_must_go_up_unless_the_authenticator_never_counts() {
        assert!(counter_advanced(0, 0), "never counts");
        assert!(counter_advanced(1, 0));
        assert!(counter_advanced(6, 5));
        assert!(!counter_advanced(5, 5), "repeated");
        assert!(!counter_advanced(4, 5), "went back: a possible clone");
        assert!(!counter_advanced(0, 5), "reset to zero after counting");
    }

    #[test]
    fn registration_checks_the_ceremony_the_challenge_the_origin_and_the_id() {
        let Some(made) = made_by_python("es256", 0) else {
            eprintln!("skipped: uv is not on PATH");
            return;
        };
        let register = |credential: &Value, challenge: &[u8], relying: Relying<'_>| verify_registration(credential, challenge, relying);

        assert!(register(&made.registration, REGISTER_CHALLENGE, relying()).is_ok());
        assert!(register(&made.registration, b"nope", relying()).is_err());
        assert!(register(&made.registration, REGISTER_CHALLENGE, Relying { rp_id: "evil.example", origin: ORIGIN }).is_err());
        assert!(register(&made.registration, REGISTER_CHALLENGE, Relying { rp_id: RP, origin: "https://recipe-box.localhost" }).is_err());
        let mut wrong_id = made.registration.clone();
        wrong_id["rawId"] = json!(b64url_encode(b"someone else's credential"));
        assert!(register(&wrong_id, REGISTER_CHALLENGE, relying()).is_err(), "rawId must be the attested id");
        let mut as_assertion = made.registration.clone();
        as_assertion["response"]["clientDataJSON"] = made.assertion["response"]["clientDataJSON"].clone();
        assert!(register(&as_assertion, LOGIN_CHALLENGE, relying()).is_err(), "an assertion's client data can't stand in");
        assert!(register(&json!({"type": "public-key"}), REGISTER_CHALLENGE, relying()).is_err());
        assert!(register(&json!("text"), REGISTER_CHALLENGE, relying()).is_err());
    }
}
