//! Google sign-in: the OAuth authorization-code flow with PKCE, and verifying the ID token
//! Google answers with. Port of `backend/app/services/google_oauth.py` (google-auth,
//! google-auth-oauthlib there; the documented HTTP endpoints and `jsonwebtoken` here).
//!
//! Where Google redirects the browser depends on the kind of client in the credentials file
//! (see `ClientSecrets::redirect_uri`): a Desktop client to the API's own port on localhost,
//! a Web client to the API under the app's public address. Either way the session cookie is
//! set afterwards, by `/auth/complete` (see `auth_routes.rs`).

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const SIGN_IN_SCOPES: [&str; 3] =
    ["openid", "https://www.googleapis.com/auth/userinfo.email", "https://www.googleapis.com/auth/userinfo.profile"];

/// Google's published signing keys, as a JWK set.
const GOOGLE_CERTS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const ISSUERS: [&str; 2] = ["accounts.google.com", "https://accounts.google.com"];
/// How long fetched signing keys are trusted before they are fetched again. Google rotates
/// them about daily and publishes the old ones well ahead.
const CERTS_TTL: Duration = Duration::from_secs(3600);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// OAuth state while the user is on Google's page, as in Python.
const FLOW_TTL: Duration = Duration::from_secs(600);
/// Between the localhost callback and `/auth/complete`.
const TICKET_TTL: Duration = Duration::from_secs(60);

// ai: claude-sonnet-5-5 | 2026-12-18
/// Short-lived, single-use values keyed by a random token: OAuth state (state to PKCE
/// verifier and context) and one-time sign-in tickets. In-process, like the Python one:
/// this app runs one API process, and an entry lost to a restart only means the user clicks
/// sign-in again.
pub struct PendingStore<T> {
    ttl: Duration,
    items: Mutex<HashMap<String, (Instant, T)>>,
}

impl<T> PendingStore<T> {
    pub fn new(ttl: Duration) -> Self {
        Self { ttl, items: Mutex::new(HashMap::new()) }
    }

    /// Stores `value` under a new random token and returns the token.
    pub fn put(&self, value: T) -> String {
        let token = random_token(32);
        self.add(token.clone(), value);
        token
    }

    /// Stores `value` under a key the caller already has (the OAuth state).
    pub fn add(&self, key: String, value: T) {
        let now = Instant::now();
        let mut items = self.items.lock().expect("pending store lock");
        // Drop abandoned entries (a user who never finished the Google page).
        items.retain(|_, (expires, _)| *expires > now);
        items.insert(key, (now + self.ttl, value));
    }

    /// The value for `key` if it exists and hasn't expired; consumes it either way.
    pub fn pop(&self, key: &str) -> Option<T> {
        let entry = self.items.lock().expect("pending store lock").remove(key)?;
        (entry.0 > Instant::now()).then_some(entry.1)
    }
}

/// `length` random bytes as URL-safe text.
fn random_token(length: usize) -> String {
    let mut bytes = vec![0u8; length];
    for byte in &mut bytes {
        *byte = rand::random();
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// What a Google flow was started for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    SignIn,
    Link,
    Reauth,
}

/// What `/auth/callback` needs to know about a flow while the user is on Google's page.
#[derive(Clone, Debug)]
pub struct FlowState {
    pub code_verifier: String,
    pub purpose: Purpose,
    /// Link and re-auth: who started it, and from which session.
    pub user_id: Option<i32>,
    pub session_id: Option<i32>,
}

/// Who signed in with Google, from a verified ID token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoogleIdentity {
    /// Google's stable account id (`sub`); emails can change hands.
    pub subject: String,
    /// Lower-cased.
    pub email: String,
    pub email_verified: bool,
    pub name: Option<String>,
    /// When the user last typed their Google password (epoch seconds), if Google says.
    pub auth_time: Option<i64>,
}

/// What `/auth/complete` acts on: a sign-in's user and household, or a verified Google
/// identity for the link or re-auth the session started.
#[derive(Clone, Debug)]
pub struct Ticket {
    /// For a Web client: the OAuth state the finishing browser must still hold.
    pub browser_state: Option<String>,
    pub purpose: Purpose,
    pub user_id: i32,
    pub tenant_id: Option<i32>,
    pub session_id: Option<i32>,
    pub identity: Option<GoogleIdentity>,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why a Google step failed. Details go to the log; the user is only told it failed.
#[derive(Debug)]
pub enum GoogleError {
    /// No usable `google_credentials.json`.
    NotConfigured(String),
    /// Google (or the network to it) refused or failed.
    Exchange(String),
    /// The ID token didn't verify, or lacked something a sign-in needs.
    InvalidToken(String),
}

impl fmt::Display for GoogleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured(why) | Self::Exchange(why) | Self::InvalidToken(why) => formatter.write_str(why),
        }
    }
}

impl std::error::Error for GoogleError {}

/// The OAuth client from Google Cloud Console's downloaded credentials file.
#[derive(Clone, Debug)]
pub struct ClientSecrets {
    pub client_id: String,
    client_secret: String,
    pub auth_uri: String,
    pub token_uri: String,
    kind: ClientKind,
}

// ai: claude-sonnet-5-6 | 2026-12-27
/// The two kinds of OAuth client Google Cloud Console hands out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientKind {
    /// "Desktop app": may only redirect to the machine the browser runs on.
    Installed,
    /// "Web application": redirects to an address registered in the console.
    Web,
}

#[derive(Deserialize)]
struct SecretsFile {
    installed: Option<RawSecrets>,
    web: Option<RawSecrets>,
}

#[derive(Deserialize)]
struct RawSecrets {
    client_id: String,
    client_secret: String,
    auth_uri: String,
    token_uri: String,
}

impl ClientSecrets {
    /// The client's secret, for the token file that lets the saved token be refreshed later.
    pub fn client_secret(&self) -> &str {
        &self.client_secret
    }

    // ai: claude-sonnet-5-6 | 2026-12-27
    /// A Web client redirects to a public address, so another person's browser can reach the
    /// callback. Its flows must be tied to the browser that started them (`oauth_cookie`).
    pub fn is_web(&self) -> bool {
        self.kind == ClientKind::Web
    }

    // ai: claude-sonnet-5-6 | 2026-12-27
    /// Where Google sends the browser back to, for the API route `path`. A Web client needs
    /// exactly this address registered as an authorized redirect URI.
    pub fn redirect_uri(&self, public_url: &str, api_public_prefix: &str, api_port: u16, path: &str) -> String {
        match self.kind {
            ClientKind::Installed => format!("http://localhost:{api_port}{path}"),
            ClientKind::Web => format!("{public_url}{api_public_prefix}{path}"),
        }
    }

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// Reads the credentials file (an `installed` or `web` client).
    pub fn load(path: &Path) -> Result<Self, GoogleError> {
        let text = std::fs::read_to_string(path).map_err(|_| {
            GoogleError::NotConfigured(format!(
                "{} not found in backend/credentials/. Download OAuth client credentials (Desktop app, or Web application for a public address) from Google Cloud Console and save them there.",
                path.file_name().and_then(|name| name.to_str()).unwrap_or("google_credentials.json")
            ))
        })?;
        let file: SecretsFile = serde_json::from_str(&text)
            .map_err(|error| GoogleError::NotConfigured(format!("the Google credentials file is not valid: {error}")))?;
        // ai: claude-sonnet-5-6 | 2026-12-27
        let (raw, kind) = file
            .installed
            .map(|raw| (raw, ClientKind::Installed))
            .or_else(|| file.web.map(|raw| (raw, ClientKind::Web)))
            .ok_or_else(|| GoogleError::NotConfigured("the Google credentials file has no 'installed' or 'web' client".to_owned()))?;
        Ok(Self { client_id: raw.client_id, client_secret: raw.client_secret, auth_uri: raw.auth_uri, token_uri: raw.token_uri, kind })
    }
}

/// A Google signing key: its id and RSA public parts.
#[derive(Clone, Deserialize)]
struct Jwk {
    kid: String,
    n: String,
    e: String,
}

#[derive(Deserialize)]
struct JwkSet {
    keys: Vec<Jwk>,
}

struct CertCache {
    fetched: Option<Instant>,
    keys: Vec<Jwk>,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// What Google's token endpoint hands back for an authorization code.
#[derive(Clone, Deserialize)]
pub struct TokenGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Seconds the access token lives.
    pub expires_in: Option<i64>,
    /// The scopes actually granted, space-separated.
    pub scope: Option<String>,
    pub id_token: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    sub: Option<String>,
    email: Option<String>,
    email_verified: Option<Value>,
    name: Option<String>,
    auth_time: Option<i64>,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Google's side of sign-in, plus the pending flows. Cloning is cheap (shared handles).
#[derive(Clone)]
pub struct GoogleOAuth {
    http: reqwest::Client,
    certs_url: String,
    certs: Arc<Mutex<CertCache>>,
    pub flows: Arc<PendingStore<FlowState>>,
    pub tickets: Arc<PendingStore<Ticket>>,
}

impl GoogleOAuth {
    pub fn new() -> Result<Self, reqwest::Error> {
        Self::with_certs_url(GOOGLE_CERTS_URL)
    }

    /// Where Google's signing keys are fetched from; only tests use another.
    pub fn with_certs_url(certs_url: &str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: reqwest::Client::builder().timeout(HTTP_TIMEOUT).build()?,
            certs_url: certs_url.to_owned(),
            certs: Arc::new(Mutex::new(CertCache { fetched: None, keys: Vec::new() })),
            flows: Arc::new(PendingStore::new(FLOW_TTL)),
            tickets: Arc::new(PendingStore::new(TICKET_TTL)),
        })
    }

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// The URL to send the browser to, with a fresh state and PKCE verifier: `(url, state,
    /// code_verifier)`. `scopes` is what is asked for; `extra` are the flow's own parameters
    /// (`prompt`, `max_age`).
    pub fn authorization_url(
        &self,
        client: &ClientSecrets,
        redirect_uri: &str,
        scopes: &[&str],
        extra: &[(&str, &str)],
    ) -> Result<(String, String, String), GoogleError> {
        let verifier = random_token(64);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_token(24);
        let mut url = Url::parse(&client.auth_uri)
            .map_err(|error| GoogleError::NotConfigured(format!("the credentials file's auth_uri is not a URL: {error}")))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &client.client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("scope", &scopes.join(" "))
                .append_pair("state", &state)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("access_type", "offline");
            for (name, value) in extra {
                query.append_pair(name, value);
            }
        }
        Ok((url.to_string(), state, verifier))
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    /// Trades the authorization code (and PKCE verifier) for tokens.
    pub async fn exchange_code(
        &self,
        client: &ClientSecrets,
        redirect_uri: &str,
        code: &str,
        verifier: &str,
    ) -> Result<TokenGrant, GoogleError> {
        let response = self
            .http
            .post(&client.token_uri)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("client_id", client.client_id.as_str()),
                ("client_secret", client.client_secret.as_str()),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|error| GoogleError::Exchange(format!("could not reach Google's token endpoint: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            // The body names the problem ("invalid_grant") and never carries a secret.
            let body = response.text().await.unwrap_or_default();
            return Err(GoogleError::Exchange(format!("Google's token endpoint answered {status}: {body}")));
        }
        response.json().await.map_err(|error| GoogleError::Exchange(format!("unreadable token response: {error}")))
    }

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// Trades the authorization code for tokens and returns the verified identity.
    pub async fn identity_from_code(
        &self,
        client: &ClientSecrets,
        redirect_uri: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GoogleIdentity, GoogleError> {
        let grant = self.exchange_code(client, redirect_uri, code, verifier).await?;
        let raw = grant
            .id_token
            .ok_or_else(|| GoogleError::InvalidToken("Google returned no ID token; was the openid scope requested?".to_owned()))?;
        self.verify_id_token(&raw, &client.client_id).await
    }

    /// A signing key by id: from the cache, or after fetching Google's current set.
    async fn signing_key(&self, kid: &str) -> Result<Jwk, GoogleError> {
        let cached = {
            let cache = self.certs.lock().expect("cert cache lock");
            let fresh = cache.fetched.is_some_and(|at| at.elapsed() < CERTS_TTL);
            cache.keys.iter().find(|key| key.kid == kid).cloned().filter(|_| fresh)
        };
        if let Some(key) = cached {
            return Ok(key);
        }
        let set: JwkSet = self
            .http
            .get(&self.certs_url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| GoogleError::Exchange(format!("could not fetch Google's signing keys: {error}")))?
            .json()
            .await
            .map_err(|error| GoogleError::Exchange(format!("unreadable signing keys: {error}")))?;
        let found = set.keys.iter().find(|key| key.kid == kid).cloned();
        *self.certs.lock().expect("cert cache lock") = CertCache { fetched: Some(Instant::now()), keys: set.keys };
        found.ok_or_else(|| GoogleError::InvalidToken("the ID token is signed with a key Google does not publish".to_owned()))
    }

    // ai: claude-sonnet-5-5 | 2026-12-18
    /// Checks signature, audience, issuer and expiry, and returns who signed in. Errors for
    /// a token that fails any of them, or has no email or subject.
    pub async fn verify_id_token(&self, raw: &str, client_id: &str) -> Result<GoogleIdentity, GoogleError> {
        let invalid = |why: String| GoogleError::InvalidToken(why);
        let header = decode_header(raw).map_err(|error| invalid(format!("unreadable ID token header: {error}")))?;
        if header.alg != Algorithm::RS256 {
            return Err(invalid(format!("unexpected ID token algorithm {:?}", header.alg)));
        }
        let kid = header.kid.ok_or_else(|| invalid("the ID token names no signing key".to_owned()))?;
        let key = self.signing_key(&kid).await?;
        let decoding_key =
            DecodingKey::from_rsa_components(&key.n, &key.e).map_err(|error| invalid(format!("bad signing key: {error}")))?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[client_id]);
        validation.set_issuer(&ISSUERS);
        validation.leeway = 0; // google-auth's default clock skew
        validation.set_required_spec_claims(&["exp", "aud", "iss"]);
        let claims = decode::<Claims>(raw, &decoding_key, &validation)
            .map_err(|error| invalid(format!("the ID token failed verification: {error}")))?
            .claims;

        let email =
            claims.email.filter(|email| !email.is_empty()).ok_or_else(|| invalid("Google ID token has no email claim.".to_owned()))?;
        let subject = claims.sub.filter(|sub| !sub.is_empty()).ok_or_else(|| invalid("Google ID token has no sub claim.".to_owned()))?;
        Ok(GoogleIdentity {
            subject,
            email: email.trim().to_lowercase(),
            email_verified: matches!(&claims.email_verified, Some(Value::Bool(true)))
                || claims.email_verified == Some(Value::String("true".to_owned())),
            name: claims.name,
            auth_time: claims.auth_time,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_value_can_be_taken_once_and_only_before_it_expires() {
        let store = PendingStore::new(Duration::from_secs(60));
        let token = store.put("payload");

        assert_eq!(store.pop(&token), Some("payload"));
        assert_eq!(store.pop(&token), None, "single use");
        assert_eq!(store.pop("never-stored"), None);

        let short = PendingStore::new(Duration::from_millis(1));
        short.add("k".to_owned(), 1);
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(short.pop("k"), None, "expired");
    }

    #[test]
    fn tokens_are_url_safe_and_do_not_repeat() {
        let first = random_token(32);
        let second = random_token(32);

        assert_ne!(first, second);
        assert_eq!(first.len(), 43);
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn the_authorization_url_carries_pkce_state_scopes_and_the_flows_parameters() {
        let client = ClientSecrets {
            client_id: "client-1".to_owned(),
            client_secret: "secret".to_owned(),
            auth_uri: "https://accounts.example/auth".to_owned(),
            token_uri: "https://accounts.example/token".to_owned(),
            kind: ClientKind::Installed,
        };
        let google = GoogleOAuth::new().unwrap();

        let (url, state, verifier) = google
            .authorization_url(&client, "http://localhost:8001/auth/callback", &SIGN_IN_SCOPES, &[("prompt", "login"), ("max_age", "0")])
            .unwrap();

        let parsed = Url::parse(&url).unwrap();
        let query: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(parsed.origin().ascii_serialization(), "https://accounts.example");
        assert_eq!(query["state"], state);
        assert_eq!(query["client_id"], "client-1");
        assert_eq!(query["redirect_uri"], "http://localhost:8001/auth/callback");
        assert_eq!(query["scope"], SIGN_IN_SCOPES.join(" "));
        assert_eq!((query["prompt"].as_str(), query["max_age"].as_str()), ("login", "0"));
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["code_challenge"], URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())));
        assert!((43..=128).contains(&verifier.len()), "RFC 7636 verifier length");
    }

    #[test]
    fn credentials_load_from_an_installed_or_web_client_and_a_missing_file_says_what_to_do() {
        let directory = std::env::temp_dir().join(format!("rbx-google-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let body = |key: &str| {
            format!(r#"{{"{key}": {{"client_id": "id", "client_secret": "s", "auth_uri": "https://a", "token_uri": "https://t"}}}}"#)
        };
        for key in ["installed", "web"] {
            let path = directory.join(format!("{key}.json"));
            std::fs::write(&path, body(key)).unwrap();
            assert_eq!(ClientSecrets::load(&path).unwrap().client_id, "id", "{key}");
        }
        std::fs::write(directory.join("other.json"), r#"{"service_account": {}}"#).unwrap();

        assert!(matches!(ClientSecrets::load(&directory.join("other.json")), Err(GoogleError::NotConfigured(_))));
        let missing = ClientSecrets::load(&directory.join("google_credentials.json")).unwrap_err();
        assert!(missing.to_string().contains("google_credentials.json not found in backend/credentials/"), "{missing}");
        std::fs::remove_dir_all(directory).ok();
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// A stand-in for Google: a token endpoint that answers with an ID token signed by a
/// throwaway key (src/test_fixtures/google_test_key.pem, generated only for these tests),
/// and the key set that verifies it.
#[cfg(test)]
pub mod fake {
    use std::path::PathBuf;

    use axum::extract::State;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{Value, json};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::test_support::serve;

    const KEY_PEM: &str = include_str!("test_fixtures/google_test_key.pem");
    const KEY_N: &str = "u9IZRxmQF-fYw3_eDGYJqg6dD4_WNhQvcZUZRTi-Hxjg12mxmydY2DldZgjXCTfygg87ngG3BsZY_5vIO56X51xXXUNUxXjT6hIFfHp6vHLppwWFRwMbA5XNm7M-1cHLQa4jOR46RlEnOQPrG67_xE0ebqCx8LJOafM-Xodk4kpy5UwpbkXg6O1fxzN0XAs9SmPgJleE60nBzLWiBjCnsY95DmMmje7Op_esmLiUmZqGso8QHXzWFgTxckgWsAzfA3ahj3zA93olbtlkSnyW7PriOUorU8du69LoISeJBSdlfAO-vqArAElXmxJQEkyvE3SAz6ynHNHMOLZM1KsgQw";
    pub const CLIENT_ID: &str = "test-client.apps.googleusercontent.com";
    pub const KEY_ID: &str = "test-key-1";

    pub fn now() -> i64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
    }

    /// An ID token signed with the test key. `claims` is merged over valid defaults.
    pub fn id_token(claims: Value) -> String {
        sign(KEY_ID, claims)
    }

    pub fn sign(kid: &str, claims: Value) -> String {
        let mut all = json!({
            "iss": "https://accounts.google.com",
            "aud": CLIENT_ID,
            "exp": now() + 3600,
            "iat": now(),
            "auth_time": now(),
            "sub": "google-sub-1",
            "email": "cook@example.com",
            "email_verified": true,
            "name": "Cook Example",
        });
        for (key, value) in claims.as_object().expect("claims is an object") {
            if value.is_null() {
                all.as_object_mut().unwrap().remove(key);
            } else {
                all[key] = value.clone();
            }
        }
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_owned());
        jsonwebtoken::encode(&header, &all, &EncodingKey::from_rsa_pem(KEY_PEM.as_bytes()).unwrap()).unwrap()
    }

    pub type Forms = Arc<Mutex<Vec<HashMap<String, String>>>>;

    pub struct FakeGoogle {
        pub base: String,
        /// What the token endpoint signs next; `null` keys drop a default claim.
        pub claims: Arc<Mutex<Value>>,
        /// Every form the token endpoint received.
        pub forms: Forms,
    }

    struct Inner {
        claims: Arc<Mutex<Value>>,
        forms: Forms,
    }

    pub async fn fake_google() -> FakeGoogle {
        let claims = Arc::new(Mutex::new(json!({})));
        let forms: Forms = Arc::default();
        let inner = Arc::new(Inner { claims: claims.clone(), forms: forms.clone() });
        let routes = Router::new()
            .route(
                "/token",
                post(|State(inner): State<Arc<Inner>>, body: String| async move {
                    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                    inner.forms.lock().unwrap().push(form);
                    let claims = inner.claims.lock().unwrap().clone();
                    Json(json!({
                        "id_token": id_token(claims),
                        "access_token": "fake-access-token",
                        "refresh_token": "fake-refresh-token",
                        "expires_in": 3599,
                        "scope": "https://www.googleapis.com/auth/gmail.readonly",
                        "token_type": "Bearer"
                    }))
                }),
            )
            .route(
                "/certs",
                get(|| async {
                    Json(json!({"keys": [{"kid": KEY_ID, "kty": "RSA", "alg": "RS256", "use": "sig", "n": KEY_N, "e": "AQAB"}]}))
                }),
            )
            .with_state(inner);
        let port = serve(routes).await;
        FakeGoogle { base: format!("http://127.0.0.1:{port}"), claims, forms }
    }

    impl FakeGoogle {
        pub fn certs_url(&self) -> String {
            format!("{}/certs", self.base)
        }

        /// A `google_credentials.json` for an "installed" client that talks to this fake.
        pub fn credentials_file(&self, name: &str) -> PathBuf {
            self.write_credentials("installed", name)
        }

        /// The same for a "web" client.
        pub fn web_credentials_file(&self, name: &str) -> PathBuf {
            self.write_credentials("web", name)
        }

        fn write_credentials(&self, kind: &str, name: &str) -> PathBuf {
            let directory = std::env::temp_dir().join(format!("rbx-google-creds-{}", std::process::id()));
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join(name);
            let body = json!({kind: {
                "client_id": CLIENT_ID,
                "client_secret": "test-secret",
                "auth_uri": format!("{}/auth", self.base),
                "token_uri": format!("{}/token", self.base),
            }});
            std::fs::write(&path, body.to_string()).unwrap();
            path
        }

        pub fn set_claims(&self, claims: Value) {
            *self.claims.lock().unwrap() = claims;
        }

        pub fn oauth(&self) -> GoogleOAuth {
            GoogleOAuth::with_certs_url(&self.certs_url()).unwrap()
        }
    }
}

#[cfg(test)]
mod verification_tests {
    use serde_json::json;

    use super::fake::*;
    use super::*;

    async fn verify(google: &FakeGoogle, token: &str) -> Result<GoogleIdentity, GoogleError> {
        google.oauth().verify_id_token(token, CLIENT_ID).await
    }

    #[tokio::test]
    async fn a_good_token_gives_the_identity_with_the_email_lower_cased() {
        let google = fake_google().await;

        let identity = verify(&google, &id_token(json!({"email": "Cook@Example.COM"}))).await.unwrap();

        assert_eq!(identity.subject, "google-sub-1");
        assert_eq!(identity.email, "cook@example.com");
        assert!(identity.email_verified);
        assert_eq!(identity.name.as_deref(), Some("Cook Example"));
        assert!(identity.auth_time.is_some());
    }

    #[tokio::test]
    async fn a_token_for_another_app_an_expired_one_or_another_issuer_is_refused() {
        let google = fake_google().await;

        for (why, claims) in [
            ("audience", json!({"aud": "someone-elses-client"})),
            ("expired", json!({"exp": now() - 60})),
            ("issuer", json!({"iss": "https://evil.example"})),
        ] {
            let result = verify(&google, &id_token(claims)).await;
            assert!(matches!(result, Err(GoogleError::InvalidToken(_))), "{why}: {result:?}");
        }
    }

    #[tokio::test]
    async fn a_token_without_an_email_or_subject_is_refused() {
        let google = fake_google().await;

        for claims in [json!({"email": null}), json!({"sub": null})] {
            let result = verify(&google, &id_token(claims.clone())).await;
            assert!(matches!(result, Err(GoogleError::InvalidToken(_))), "{claims}: {result:?}");
        }
    }

    #[tokio::test]
    async fn a_token_signed_with_a_key_google_does_not_publish_is_refused() {
        let google = fake_google().await;

        let result = verify(&google, &sign("unknown-kid", json!({}))).await;

        assert!(matches!(result, Err(GoogleError::InvalidToken(_))), "{result:?}");
    }

    #[tokio::test]
    async fn a_token_whose_signature_was_tampered_with_is_refused() {
        let google = fake_google().await;
        let token = id_token(json!({}));
        let (head, signature) = token.rsplit_once('.').unwrap();
        let forged = format!("{head}.{}", signature.chars().rev().collect::<String>());

        let result = verify(&google, &forged).await;

        assert!(result.is_err(), "{result:?}");
    }

    #[tokio::test]
    async fn an_unsigned_token_is_refused() {
        let google = fake_google().await;
        let unsigned = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(r#"{"iss":"https://accounts.google.com","aud":"x","sub":"s","email":"a@b.c"}"#)
        );

        assert!(verify(&google, &unsigned).await.is_err());
    }

    #[tokio::test]
    async fn the_code_exchange_sends_the_pkce_verifier_and_returns_the_identity() {
        let google = fake_google().await;
        let client = ClientSecrets::load(&google.credentials_file("exchange.json")).unwrap();

        let identity =
            google.oauth().identity_from_code(&client, "http://localhost:8001/auth/callback", "the-code", "the-verifier").await.unwrap();

        assert_eq!(identity.email, "cook@example.com");
        let forms = google.forms.lock().unwrap();
        assert_eq!(forms[0]["code"], "the-code");
        assert_eq!(forms[0]["code_verifier"], "the-verifier");
        assert_eq!(forms[0]["grant_type"], "authorization_code");
        assert_eq!(forms[0]["redirect_uri"], "http://localhost:8001/auth/callback");
    }
}
