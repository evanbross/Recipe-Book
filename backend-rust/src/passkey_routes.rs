//! Passkeys: register, sign in, re-confirm, rename and remove. Port of
//! backend/app/routes/auth_passkeys.py and `PasskeyService` in
//! backend/app/services/sign_in_methods.py; the cryptography is in `webauthn.rs`.
//!
//! Resident keys are required, so sign-in needs no username: the authenticator offers the
//! passkeys it holds for this site. Each ceremony is a flow: `.../options` issues a challenge
//! and a flow id, `.../verify` takes the flow id and what the authenticator returned. A flow
//! is single-use and started for one purpose and user, so it can't be finished as another.

use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::app::AppState;
use crate::auth::{
    AUTH_METHOD_PASSKEY, AuthContext, create_session, mark_reauthenticated, require_app_origin, require_recent_auth, session_cookie,
};
use crate::error::{ApiError, FieldIssue, is_unique_violation};
use crate::extract::{ValidJson, ValidPath};
use crate::sign_in::{self, PasskeyOut, SignInError};
use crate::webauthn::{self, ALG_EDDSA, ALG_ES256, ALG_RS256, Relying, b64url_decode, b64url_encode};

pub const FLOW_TTL: Duration = Duration::from_secs(300);
const RP_NAME: &str = "RecipeBox";
const TIMEOUT_MS: u32 = 60_000;
/// `AuthenticatorTransport` values (WebAuthn §5.8.4); anything else a browser sends is dropped.
const TRANSPORTS: [&str; 6] = ["usb", "nfc", "ble", "smart-card", "hybrid", "internal"];

// ai: claude-sonnet-5-5 | 2026-12-18
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowPurpose {
    Register,
    Authenticate,
}

/// A WebAuthn ceremony in progress: the challenge we issued and for whom. `user_id` is
/// `None` only for a sign-in, where the passkey itself names the user.
#[derive(Clone, Debug)]
pub struct PasskeyFlow {
    purpose: FlowPurpose,
    challenge: Vec<u8>,
    user_id: Option<i32>,
}

fn new_challenge() -> Vec<u8> {
    (0..64).map(|_| rand::random::<u8>()).collect()
}

fn invalid_credentials() -> ApiError {
    ApiError::Detail(StatusCode::UNAUTHORIZED, "invalid_credentials".to_owned())
}

/// The relying party this server is, from the public URL; a misconfigured URL is a server error.
fn relying(state: &AppState) -> Result<(String, String), ApiError> {
    let config = &state.config.auth;
    match config.webauthn_rp_id() {
        Some(rp_id) => Ok((rp_id, config.public_url.clone())),
        None => {
            tracing::error!("APP_PUBLIC_URL {:?} has no host, so passkeys cannot work", config.public_url);
            Err(ApiError::Database(sqlx::Error::RowNotFound))
        }
    }
}

/// `PublicKeyCredentialDescriptor`, in the JSON `@simplewebauthn/browser` reads.
fn descriptor(credential_id: &[u8], transports: &Value) -> Value {
    let known: Vec<&str> =
        transports.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|name| TRANSPORTS.contains(name)).collect();
    let mut entry = json!({"id": b64url_encode(credential_id), "type": "public-key"});
    if !known.is_empty() {
        entry["transports"] = json!(known);
    }
    entry
}

#[derive(Serialize)]
pub struct OptionsOut {
    flow_id: String,
    options: Value,
}

async fn stored_credentials(state: &AppState, user_id: i32) -> Result<Vec<(Vec<u8>, Value)>, ApiError> {
    Ok(sqlx::query_as("SELECT credential_id, transports FROM webauthn_credentials WHERE user_id = $1 ORDER BY id")
        .bind(user_id)
        .fetch_all(&state.pool)
        .await?)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Sign-in (`user_id` None): no allow-list, the authenticator offers what it has. Re-auth:
/// only the signed-in user's passkeys.
async fn authentication_options(state: &AppState, user_id: Option<i32>) -> Result<Json<OptionsOut>, ApiError> {
    let (rp_id, _) = relying(state)?;
    let allow: Vec<Value> = match user_id {
        Some(user_id) => stored_credentials(state, user_id).await?.iter().map(|(id, transports)| descriptor(id, transports)).collect(),
        None => Vec::new(),
    };
    let challenge = new_challenge();
    let options = json!({
        "challenge": b64url_encode(&challenge),
        "timeout": TIMEOUT_MS,
        "rpId": rp_id,
        "allowCredentials": allow,
        "userVerification": "preferred",
    });
    let flow_id = state.passkey_flows.put(PasskeyFlow { purpose: FlowPurpose::Authenticate, challenge, user_id });
    Ok(Json(OptionsOut { flow_id, options }))
}

#[derive(sqlx::FromRow)]
struct StoredPasskey {
    id: i32,
    user_id: i32,
    public_key: Vec<u8>,
    sign_count: i64,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Verifies a passkey assertion and returns its user's id. `expected_user_id` is `None` for
/// sign-in and the session's user for re-auth; a flow started for one can't finish as the
/// other. Updates the counter and last-used time; the caller commits.
async fn authenticate(
    state: &AppState,
    connection: &mut sqlx::PgConnection,
    flow_id: &str,
    credential: &Value,
    expected_user_id: Option<i32>,
) -> Result<i32, ApiError> {
    let flow = state
        .passkey_flows
        .pop(flow_id)
        .filter(|flow| flow.purpose == FlowPurpose::Authenticate && flow.user_id == expected_user_id)
        .ok_or_else(invalid_credentials)?;
    let raw_id = credential.get("rawId").and_then(Value::as_str).and_then(|raw| b64url_decode(raw).ok()).ok_or_else(invalid_credentials)?;
    let row: StoredPasskey =
        sqlx::query_as("SELECT id, user_id, public_key, sign_count FROM webauthn_credentials WHERE credential_id = $1")
            .bind(&raw_id)
            .fetch_optional(&mut *connection)
            .await?
            .filter(|row: &StoredPasskey| expected_user_id.is_none_or(|expected| row.user_id == expected))
            .ok_or_else(invalid_credentials)?;
    check_user_handle(connection, &row, credential).await?;

    let (rp_id, origin) = relying(state)?;
    let assertion = webauthn::verify_authentication(
        credential,
        &flow.challenge,
        Relying { rp_id: &rp_id, origin: &origin },
        &row.public_key,
        row.sign_count,
    )
    .map_err(|why| {
        // Includes a refused counter (a possible cloned authenticator); the message
        // names no secrets, so it goes in the log as is.
        tracing::warn!("Passkey {} sign-in did not verify: {why}", row.id);
        invalid_credentials()
    })?;
    sqlx::query("UPDATE webauthn_credentials SET sign_count = $1, backed_up = $2, last_used_at = now() WHERE id = $3")
        .bind(i64::from(assertion.new_sign_count))
        .bind(assertion.backed_up)
        .bind(row.id)
        .execute(connection)
        .await?;
    Ok(row.user_id)
}

/// A discoverable passkey returns the user handle it was created with; it must be this
/// credential's owner's handle. (The signature check doesn't cover it.)
async fn check_user_handle(connection: &mut sqlx::PgConnection, row: &StoredPasskey, credential: &Value) -> Result<(), ApiError> {
    let handle = credential.pointer("/response/userHandle").and_then(Value::as_str).filter(|handle| !handle.is_empty());
    let Some(handle) = handle else {
        return Ok(());
    };
    let owner: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT webauthn_user_handle FROM users WHERE id = $1").bind(row.user_id).fetch_one(connection).await?;
    match (b64url_decode(handle), owner) {
        (Ok(sent), Some(owner)) if sent == owner => Ok(()),
        _ => Err(invalid_credentials()),
    }
}

#[derive(Deserialize)]
pub struct VerifyBody {
    flow_id: String,
    credential: Map<String, Value>,
}

pub async fn login_options(State(state): State<AppState>) -> Result<Json<OptionsOut>, ApiError> {
    authentication_options(&state, None).await
}

pub async fn login_verify(State(state): State<AppState>, ValidJson(body): ValidJson<VerifyBody>) -> Result<Response, ApiError> {
    let credential = Value::Object(body.credential);
    let mut transaction = state.pool.begin().await?;
    // Dropped without commit on failure, which rolls back, like the Python route.
    let user_id = authenticate(&state, &mut transaction, &body.flow_id, &credential, None).await?;
    let email: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1").bind(user_id).fetch_one(&mut *transaction).await?;
    let config = &state.config.auth;
    let tenant_id = match sign_in::resolve_household(&mut transaction, config, user_id, &email).await {
        Ok(tenant_id) => tenant_id,
        Err(SignInError::Refused(refusal)) => {
            transaction.commit().await?;
            tracing::info!("Sign-in of user {user_id} refused ({}).", refusal.code());
            return Err(ApiError::forbidden(refusal.code()));
        }
        Err(other) => return Err(other.into()),
    };
    let token = create_session(&mut transaction, user_id, tenant_id, AUTH_METHOD_PASSKEY, config.session_lifetime_days).await?;
    transaction.commit().await?;
    Ok((StatusCode::NO_CONTENT, [(SET_COOKIE, session_cookie(&token, config))]).into_response())
}

pub async fn reauth_options(State(state): State<AppState>, auth: AuthContext) -> Result<Json<OptionsOut>, ApiError> {
    authentication_options(&state, Some(auth.user_id)).await
}

pub async fn reauth_verify(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(body): ValidJson<VerifyBody>,
) -> Result<StatusCode, ApiError> {
    let credential = Value::Object(body.credential);
    let mut transaction = state.pool.begin().await?;
    authenticate(&state, &mut transaction, &body.flow_id, &credential, Some(auth.user_id)).await?;
    mark_reauthenticated(&mut transaction, auth.session_id).await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── managing (signed in, recently re-authenticated, from the app itself) ──────

// ai: claude-sonnet-5-5 | 2026-12-18
pub async fn register_options(State(state): State<AppState>, headers: HeaderMap, auth: AuthContext) -> Result<Json<OptionsOut>, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let (rp_id, _) = relying(&state)?;
    // The handle passkeys know the account by: 32 random bytes, never the numeric id, which
    // would leak account order to the authenticator. Created with the first passkey; the
    // conditional update keeps two tabs from replacing each other's.
    let fresh: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    sqlx::query("UPDATE users SET webauthn_user_handle = $1 WHERE id = $2 AND webauthn_user_handle IS NULL")
        .bind(&fresh)
        .bind(auth.user_id)
        .execute(&state.pool)
        .await?;
    let (email, display_name, handle): (String, Option<String>, Vec<u8>) =
        sqlx::query_as("SELECT email, display_name, webauthn_user_handle FROM users WHERE id = $1")
            .bind(auth.user_id)
            .fetch_one(&state.pool)
            .await?;
    let existing: Vec<Value> =
        stored_credentials(&state, auth.user_id).await?.iter().map(|(id, transports)| descriptor(id, transports)).collect();
    let challenge = new_challenge();
    let options = json!({
        "rp": {"name": RP_NAME, "id": rp_id},
        "user": {
            "id": b64url_encode(&handle),
            "name": email,
            "displayName": display_name.filter(|name| !name.is_empty()).unwrap_or_else(|| email.clone()),
        },
        "challenge": b64url_encode(&challenge),
        "pubKeyCredParams": [
            {"type": "public-key", "alg": ALG_EDDSA},
            {"type": "public-key", "alg": ALG_ES256},
            {"type": "public-key", "alg": ALG_RS256},
        ],
        "timeout": TIMEOUT_MS,
        // Stops the browser making a second passkey on an authenticator that has one.
        "excludeCredentials": existing,
        "authenticatorSelection": {"residentKey": "required", "requireResidentKey": true, "userVerification": "preferred"},
        "attestation": "none",
    });
    let flow_id = state.passkey_flows.put(PasskeyFlow { purpose: FlowPurpose::Register, challenge, user_id: Some(auth.user_id) });
    Ok(Json(OptionsOut { flow_id, options }))
}

#[derive(Deserialize)]
pub struct RegisterBody {
    flow_id: String,
    credential: Map<String, Value>,
    name: Option<String>,
}

/// `PasskeyName`: stripped, 1-100 characters.
fn passkey_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    match name.chars().count() {
        0 => Err(ApiError::Validation(vec![FieldIssue::body_field("name", "String should have at least 1 character")])),
        1..=100 => Ok(name.to_owned()),
        _ => Err(ApiError::Validation(vec![FieldIssue::body_field("name", "String should have at most 100 characters")])),
    }
}

/// The transports a browser reports for re-auth's `allowCredentials`, known values only.
fn transports_of(credential: &Value) -> Value {
    let known: Vec<&str> = credential
        .pointer("/response/transports")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| TRANSPORTS.contains(name))
        .collect();
    json!(known)
}

// ai: claude-sonnet-5-5 | 2026-12-18
pub async fn register_verify(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: AuthContext,
    ValidJson(body): ValidJson<RegisterBody>,
) -> Result<(StatusCode, Json<PasskeyOut>), ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let name = body.name.as_deref().map(passkey_name).transpose()?;
    let credential = Value::Object(body.credential);
    let refused = || ApiError::bad_request("invalid_credential");

    let flow = state
        .passkey_flows
        .pop(&body.flow_id)
        .filter(|flow| flow.purpose == FlowPurpose::Register && flow.user_id == Some(auth.user_id))
        .ok_or_else(refused)?;
    let (rp_id, origin) = relying(&state)?;
    let verified =
        webauthn::verify_registration(&credential, &flow.challenge, Relying { rp_id: &rp_id, origin: &origin }).map_err(|why| {
            tracing::info!("Passkey registration did not verify: {why}");
            refused()
        })?;
    let name = name.unwrap_or_else(|| format!("Passkey {}", Utc::now().format("%Y-%m-%d")));
    let inserted: Result<PasskeyOut, sqlx::Error> = sqlx::query_as(
        "INSERT INTO webauthn_credentials (user_id, credential_id, public_key, sign_count, transports, name, backed_up, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, now()) RETURNING id, name, created_at, last_used_at, backed_up",
    )
    .bind(auth.user_id)
    .bind(&verified.credential_id)
    .bind(&verified.public_key)
    .bind(i64::from(verified.sign_count))
    .bind(transports_of(&credential))
    .bind(&name)
    .bind(verified.backed_up)
    .fetch_one(&state.pool)
    .await;
    match inserted {
        Ok(passkey) => {
            tracing::info!("User {} registered passkey.", auth.user_id);
            Ok((StatusCode::CREATED, Json(passkey)))
        }
        // The same authenticator credential registered twice.
        Err(error) if is_unique_violation(&error) => Err(refused()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
pub struct RenameBody {
    name: String,
}

pub async fn rename_passkey(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: AuthContext,
    ValidPath(passkey_id): ValidPath<i32>,
    ValidJson(body): ValidJson<RenameBody>,
) -> Result<Json<PasskeyOut>, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let name = passkey_name(&body.name)?;
    let renamed: Option<PasskeyOut> = sqlx::query_as(
        "UPDATE webauthn_credentials SET name = $1 WHERE id = $2 AND user_id = $3 \
         RETURNING id, name, created_at, last_used_at, backed_up",
    )
    .bind(name)
    .bind(passkey_id)
    .bind(auth.user_id)
    .fetch_optional(&state.pool)
    .await?;
    renamed.map(Json).ok_or_else(|| ApiError::not_found("not_found"))
}

pub async fn remove_passkey(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: AuthContext,
    ValidPath(passkey_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    let mut transaction = state.pool.begin().await?;
    let owned: Option<i32> = sqlx::query_scalar("SELECT id FROM webauthn_credentials WHERE id = $1 AND user_id = $2")
        .bind(passkey_id)
        .bind(auth.user_id)
        .fetch_optional(&mut *transaction)
        .await?;
    if owned.is_none() {
        return Err(ApiError::not_found("not_found"));
    }
    if !sign_in::has_another_method(&mut transaction, auth.user_id).await? {
        return Err(ApiError::conflict("last_method"));
    }
    sqlx::query("DELETE FROM webauthn_credentials WHERE id = $1").bind(passkey_id).execute(&mut *transaction).await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn routes() -> axum::Router<AppState> {
    use axum::routing::{patch, post};
    axum::Router::new()
        .route("/auth/passkeys/login/options", post(login_options))
        .route("/auth/passkeys/login/verify", post(login_verify))
        .route("/auth/reauth/passkey/options", post(reauth_options))
        .route("/auth/reauth/passkey/verify", post(reauth_verify))
        .route("/auth/passkeys/register/options", post(register_options))
        .route("/auth/passkeys/register/verify", post(register_verify))
        .route("/auth/passkeys/{passkey_id}", patch(rename_passkey).delete(remove_passkey))
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::http::Method;
    use ciborium::value::Value as Cbor;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::test_support::{SignedIn, TestDatabase, get, send, send_raw};

    const APP: &str = "http://recipe-box.localhost";
    const RP: &str = "recipe-box.localhost";

    /// A software authenticator: an ES256 key and a credential id.
    struct Authenticator {
        key: SigningKey,
        credential_id: Vec<u8>,
        counter: u32,
        user_handle: Option<Vec<u8>>,
    }

    impl Authenticator {
        fn new(seed: u8) -> Self {
            Self { key: SigningKey::from_slice(&[seed; 32]).unwrap(), credential_id: vec![seed; 16], counter: 0, user_handle: None }
        }

        fn cose(&self) -> Vec<u8> {
            let point = self.key.verifying_key().to_sec1_point(false);
            let entries = vec![
                (Cbor::Integer(1.into()), Cbor::Integer(2.into())),
                (Cbor::Integer(3.into()), Cbor::Integer((-7).into())),
                (Cbor::Integer((-1).into()), Cbor::Integer(1.into())),
                (Cbor::Integer((-2).into()), Cbor::Bytes(point.x().unwrap().to_vec())),
                (Cbor::Integer((-3).into()), Cbor::Bytes(point.y().unwrap().to_vec())),
            ];
            let mut out = Vec::new();
            ciborium::into_writer(&Cbor::Map(entries), &mut out).unwrap();
            out
        }

        fn client_data(kind: &str, challenge: &str) -> Vec<u8> {
            json!({"type": kind, "challenge": challenge, "origin": APP, "crossOrigin": false}).to_string().into_bytes()
        }

        /// What `navigator.credentials.create()` returns for these options.
        fn register(&self, options: &Value) -> Value {
            let challenge = options["challenge"].as_str().unwrap();
            let mut auth_data = Sha256::digest(RP.as_bytes()).to_vec();
            auth_data.push(0x01 | 0x04 | 0x40);
            auth_data.extend_from_slice(&self.counter.to_be_bytes());
            auth_data.extend_from_slice(&[0; 16]);
            auth_data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
            auth_data.extend_from_slice(&self.credential_id);
            auth_data.extend_from_slice(&self.cose());
            let mut attestation = Vec::new();
            ciborium::into_writer(
                &Cbor::Map(vec![
                    (Cbor::Text("fmt".into()), Cbor::Text("none".into())),
                    (Cbor::Text("attStmt".into()), Cbor::Map(vec![])),
                    (Cbor::Text("authData".into()), Cbor::Bytes(auth_data)),
                ]),
                &mut attestation,
            )
            .unwrap();
            json!({
                "id": b64url_encode(&self.credential_id), "rawId": b64url_encode(&self.credential_id), "type": "public-key",
                "response": {
                    "clientDataJSON": b64url_encode(&Self::client_data("webauthn.create", challenge)),
                    "attestationObject": b64url_encode(&attestation),
                    "transports": ["internal", "made-up"],
                },
            })
        }

        /// What `navigator.credentials.get()` returns; the counter goes up by one each time.
        fn assert(&mut self, options: &Value) -> Value {
            self.counter += 1;
            let client_data = Self::client_data("webauthn.get", options["challenge"].as_str().unwrap());
            let mut auth_data = Sha256::digest(RP.as_bytes()).to_vec();
            auth_data.push(0x01 | 0x04);
            auth_data.extend_from_slice(&self.counter.to_be_bytes());
            let mut signed = auth_data.clone();
            signed.extend_from_slice(&Sha256::digest(&client_data));
            let signature: Signature = self.key.sign(&signed);
            let mut response = json!({
                "clientDataJSON": b64url_encode(&client_data),
                "authenticatorData": b64url_encode(&auth_data),
                "signature": b64url_encode(signature.to_der().as_bytes()),
            });
            if let Some(handle) = &self.user_handle {
                response["userHandle"] = json!(b64url_encode(handle));
            }
            json!({"id": b64url_encode(&self.credential_id), "rawId": b64url_encode(&self.credential_id), "type": "public-key", "response": response})
        }
    }

    struct World {
        db: TestDatabase,
        app: Router,
    }

    async fn world() -> World {
        let db = TestDatabase::fresh().await;
        World { app: db.app(), db }
    }

    async fn post(world: &World, path: &str, token: Option<&str>, origin: Option<&str>, body: Value) -> (StatusCode, Value) {
        send(&world.app, Method::POST, path, token, origin, Some(body)).await
    }

    /// Registers `authenticator` for `me` through the real endpoints; returns the passkey.
    async fn enroll(world: &World, me: &SignedIn, authenticator: &mut Authenticator, name: Option<&str>) -> Value {
        let (status, issued) = post(world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{issued}");
        let handle: Vec<u8> = b64url_decode(issued["options"]["user"]["id"].as_str().unwrap()).unwrap();
        authenticator.user_handle = Some(handle);
        let mut body = json!({"flow_id": issued["flow_id"], "credential": authenticator.register(&issued["options"])});
        if let Some(name) = name {
            body["name"] = json!(name);
        }
        let (status, passkey) = post(world, "/auth/passkeys/register/verify", Some(&me.token), Some(APP), body).await;
        assert_eq!(status, StatusCode::CREATED, "{passkey}");
        passkey
    }

    async fn sign_in(world: &World, authenticator: &mut Authenticator) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let (_, issued) = post(world, "/auth/passkeys/login/options", None, None, json!({})).await;
        let body = json!({"flow_id": issued["flow_id"], "credential": authenticator.assert(&issued["options"])});
        send_raw(&world.app, Method::POST, "/auth/passkeys/login/verify", None, None, Some(body)).await
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn registering_a_passkey_stores_the_cose_key_and_lists_it_under_methods() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let mut phone = Authenticator::new(1);

        let (_, issued) = post(&world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await;
        let options = &issued["options"];
        assert_eq!(options["rp"], json!({"name": "RecipeBox", "id": RP}));
        assert_eq!(options["user"]["name"], "smiths@example.com");
        assert_eq!(
            options["authenticatorSelection"],
            json!({"residentKey": "required", "requireResidentKey": true, "userVerification": "preferred"})
        );
        assert_eq!(options["attestation"], "none");
        assert_eq!(
            options["pubKeyCredParams"].as_array().unwrap().iter().map(|p| p["alg"].as_i64().unwrap()).collect::<Vec<_>>(),
            [-8, -7, -257]
        );
        assert_eq!(options["excludeCredentials"], json!([]));
        assert_eq!(b64url_decode(options["challenge"].as_str().unwrap()).unwrap().len(), 64);

        let passkey = enroll(&world, &me, &mut phone, Some("  My phone ")).await;

        assert_eq!(passkey["name"], "My phone");
        assert_eq!(passkey["backed_up"], false);
        assert!(passkey["created_at"].as_str().unwrap().ends_with('Z'));
        let (public_key, transports, count): (Vec<u8>, Value, i64) =
            sqlx::query_as("SELECT public_key, transports, sign_count FROM webauthn_credentials").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(public_key, phone.cose(), "stored as the authenticator's COSE bytes, as py_webauthn does");
        assert_eq!(transports, json!(["internal"]), "unknown transports are dropped");
        assert_eq!(count, 0);
        let (_, methods) = get(&world.app, "/auth/methods", Some(&me.token)).await;
        assert_eq!(methods["passkeys"][0]["name"], "My phone");
        // The next registration excludes it, and the user handle stays the same.
        let (_, again) = post(&world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await;
        assert_eq!(
            again["options"]["excludeCredentials"],
            json!([{"id": b64url_encode(&phone.credential_id), "type": "public-key", "transports": ["internal"]}])
        );
        assert_eq!(again["options"]["user"]["id"], issued["options"]["user"]["id"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn registration_needs_the_app_origin_and_a_recent_proof_and_each_flow_works_once_for_its_user() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let other = world.db.signed_in("jones", true).await;
        let phone = Authenticator::new(1);

        assert_eq!(post(&world, "/auth/passkeys/register/options", None, Some(APP), json!({})).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            post(&world, "/auth/passkeys/register/options", Some(&me.token), None, json!({})).await,
            (StatusCode::FORBIDDEN, json!({"detail": "untrusted_origin"}))
        );
        let (_, issued) = post(&world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await;
        let credential = phone.register(&issued["options"]);
        let body = json!({"flow_id": issued["flow_id"], "credential": credential});
        // Another user can't finish my flow, and that burns it.
        assert_eq!(
            post(&world, "/auth/passkeys/register/verify", Some(&other.token), Some(APP), body.clone()).await,
            (StatusCode::BAD_REQUEST, json!({"detail": "invalid_credential"}))
        );
        assert_eq!(post(&world, "/auth/passkeys/register/verify", Some(&me.token), Some(APP), body).await.0, StatusCode::BAD_REQUEST);
        // A wrong challenge, a made-up flow, and a stale proof are refused too.
        let (_, issued) = post(&world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await;
        let mut other_challenge = issued["options"].clone();
        other_challenge["challenge"] = json!(b64url_encode(b"not the challenge"));
        let wrong = json!({"flow_id": issued["flow_id"], "credential": phone.register(&other_challenge)});
        assert_eq!(post(&world, "/auth/passkeys/register/verify", Some(&me.token), Some(APP), wrong).await.0, StatusCode::BAD_REQUEST);
        let made_up = json!({"flow_id": "nope", "credential": credential});
        assert_eq!(post(&world, "/auth/passkeys/register/verify", Some(&me.token), Some(APP), made_up).await.0, StatusCode::BAD_REQUEST);
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '11 minutes' WHERE user_id = $1")
            .bind(me.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(
            post(&world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await,
            (StatusCode::FORBIDDEN, json!({"detail": "reauth_required"}))
        );
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM webauthn_credentials").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(stored, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn the_same_authenticator_cannot_be_registered_twice() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let mut phone = Authenticator::new(1);
        enroll(&world, &me, &mut phone, None).await;

        let (_, issued) = post(&world, "/auth/passkeys/register/options", Some(&me.token), Some(APP), json!({})).await;
        let body = json!({"flow_id": issued["flow_id"], "credential": phone.register(&issued["options"])});

        assert_eq!(
            post(&world, "/auth/passkeys/register/verify", Some(&me.token), Some(APP), body).await,
            (StatusCode::BAD_REQUEST, json!({"detail": "invalid_credential"}))
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_passkey_signs_in_without_a_username_and_the_counter_moves_forward() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let mut phone = Authenticator::new(1);
        enroll(&world, &me, &mut phone, None).await;

        let (_, issued) = post(&world, "/auth/passkeys/login/options", None, None, json!({})).await;
        assert_eq!(issued["options"]["allowCredentials"], json!([]), "no allow-list: the authenticator offers what it has");
        assert_eq!(issued["options"]["rpId"], RP);
        let (status, headers, _) = sign_in(&world, &mut phone).await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        let token = headers
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .strip_prefix("recipe_session=")
            .unwrap()
            .to_owned();
        assert_eq!(get(&world.app, "/auth/me", Some(&token)).await.1["user"]["id"], me.user_id);
        let method: String = sqlx::query_scalar("SELECT auth_method FROM user_sessions WHERE token_hash = $1")
            .bind(crate::auth::hash_session_token(&token))
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(method, "passkey");
        let (count, used): (i64, bool) = sqlx::query_as("SELECT sign_count, last_used_at IS NOT NULL FROM webauthn_credentials")
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert_eq!((count, used), (1, true));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_replayed_cloned_or_stolen_assertion_is_refused() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let mut phone = Authenticator::new(1);
        enroll(&world, &me, &mut phone, None).await;
        let (_, issued) = post(&world, "/auth/passkeys/login/options", None, None, json!({})).await;
        let assertion = phone.assert(&issued["options"]);
        let body = json!({"flow_id": issued["flow_id"], "credential": assertion});
        let login = |body: Value| {
            let app = world.app.clone();
            async move { send(&app, Method::POST, "/auth/passkeys/login/verify", None, None, Some(body)).await }
        };

        assert_eq!(login(body.clone()).await.0, StatusCode::NO_CONTENT);
        // The same response again: the flow is spent.
        assert_eq!(login(body).await, (StatusCode::UNAUTHORIZED, json!({"detail": "invalid_credentials"})));
        // A fresh flow, but the authenticator's counter went backwards (a clone).
        phone.counter = 0;
        assert_eq!(sign_in(&world, &mut phone).await.0, StatusCode::UNAUTHORIZED);
        // An unknown credential, and a signature for another challenge.
        assert_eq!(sign_in(&world, &mut Authenticator::new(9)).await.0, StatusCode::UNAUTHORIZED);
        let (_, one) = post(&world, "/auth/passkeys/login/options", None, None, json!({})).await;
        let (_, two) = post(&world, "/auth/passkeys/login/options", None, None, json!({})).await;
        phone.counter = 50;
        let mismatched = json!({"flow_id": one["flow_id"], "credential": phone.assert(&two["options"])});
        assert_eq!(login(mismatched).await.0, StatusCode::UNAUTHORIZED);
        // After all that, the real authenticator still works.
        phone.counter = 100;
        assert_eq!(sign_in(&world, &mut phone).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn the_user_handle_must_belong_to_the_passkeys_owner() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let mut phone = Authenticator::new(1);
        enroll(&world, &me, &mut phone, None).await;

        phone.user_handle = Some(b"someone else's handle".to_vec());
        let wrong = sign_in(&world, &mut phone).await.0;
        phone.user_handle = None;
        let none_sent = sign_in(&world, &mut phone).await.0;

        assert_eq!(wrong, StatusCode::UNAUTHORIZED);
        assert_eq!(none_sent, StatusCode::NO_CONTENT, "authenticators that don't return a handle still work");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn a_user_without_a_household_who_is_not_invited_is_refused() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let mut phone = Authenticator::new(1);
        enroll(&world, &me, &mut phone, None).await;
        sqlx::query("DELETE FROM tenant_memberships").execute(&world.db.pool).await.unwrap();

        let (status, headers, body) = sign_in(&world, &mut phone).await;

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"detail": "not_invited"}));
        assert!(headers.get(SET_COOKIE).is_none());
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn reauth_offers_only_the_users_own_passkeys_and_refreshes_the_proof() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let other = world.db.signed_in("jones", true).await;
        let (mut mine, mut theirs) = (Authenticator::new(1), Authenticator::new(2));
        enroll(&world, &me, &mut mine, None).await;
        enroll(&world, &other, &mut theirs, None).await;
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '1 hour'").execute(&world.db.pool).await.unwrap();

        assert_eq!(post(&world, "/auth/reauth/passkey/options", None, None, json!({})).await.0, StatusCode::UNAUTHORIZED);
        let (_, issued) = post(&world, "/auth/reauth/passkey/options", Some(&me.token), None, json!({})).await;
        assert_eq!(issued["options"]["allowCredentials"].as_array().unwrap().len(), 1);
        assert_eq!(issued["options"]["allowCredentials"][0]["id"], b64url_encode(&mine.credential_id));
        // Someone else's passkey doesn't re-confirm me, and a sign-in flow can't be used here.
        let stolen = json!({"flow_id": issued["flow_id"], "credential": theirs.assert(&issued["options"])});
        assert_eq!(post(&world, "/auth/reauth/passkey/verify", Some(&me.token), None, stolen).await.0, StatusCode::UNAUTHORIZED);
        let (_, login_flow) = post(&world, "/auth/passkeys/login/options", None, None, json!({})).await;
        let wrong_flow = json!({"flow_id": login_flow["flow_id"], "credential": mine.assert(&login_flow["options"])});
        assert_eq!(post(&world, "/auth/reauth/passkey/verify", Some(&me.token), None, wrong_flow).await.0, StatusCode::UNAUTHORIZED);
        let stale: bool =
            sqlx::query_scalar("SELECT authenticated_at < now() - interval '30 minutes' FROM user_sessions WHERE user_id = $1")
                .bind(me.user_id)
                .fetch_one(&world.db.pool)
                .await
                .unwrap();
        assert!(stale);

        let (_, issued) = post(&world, "/auth/reauth/passkey/options", Some(&me.token), None, json!({})).await;
        let good = json!({"flow_id": issued["flow_id"], "credential": mine.assert(&issued["options"])});
        assert_eq!(post(&world, "/auth/reauth/passkey/verify", Some(&me.token), None, good).await.0, StatusCode::NO_CONTENT);

        let fresh: bool = sqlx::query_scalar("SELECT authenticated_at > now() - interval '1 minute' FROM user_sessions WHERE user_id = $1")
            .bind(me.user_id)
            .fetch_one(&world.db.pool)
            .await
            .unwrap();
        assert!(fresh);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn renaming_and_removing_a_passkey_need_the_app_origin_a_recent_proof_and_ownership() {
        let world = world().await;
        let me = world.db.signed_in("smiths", true).await;
        let other = world.db.signed_in("jones", true).await;
        let (mut first, mut second, mut theirs) = (Authenticator::new(1), Authenticator::new(2), Authenticator::new(3));
        let one = enroll(&world, &me, &mut first, Some("One")).await["id"].as_i64().unwrap();
        let two = enroll(&world, &me, &mut second, Some("Two")).await["id"].as_i64().unwrap();
        let foreign = enroll(&world, &other, &mut theirs, None).await["id"].as_i64().unwrap();
        let call = |method: Method, id: i64, origin: Option<&'static str>, body: Option<Value>| {
            let app = world.app.clone();
            let token = me.token.clone();
            async move { send(&app, method, &format!("/auth/passkeys/{id}"), Some(&token), origin, body).await }
        };

        assert_eq!(
            call(Method::PATCH, one, None, Some(json!({"name": "x"}))).await,
            (StatusCode::FORBIDDEN, json!({"detail": "untrusted_origin"}))
        );
        assert_eq!(
            call(Method::PATCH, foreign, Some(APP), Some(json!({"name": "x"}))).await,
            (StatusCode::NOT_FOUND, json!({"detail": "not_found"}))
        );
        assert_eq!(call(Method::PATCH, one, Some(APP), Some(json!({"name": "   "}))).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, renamed) = call(Method::PATCH, one, Some(APP), Some(json!({"name": "  Laptop  "}))).await;
        assert_eq!((status, renamed["name"].as_str()), (StatusCode::OK, Some("Laptop")));
        assert_eq!(call(Method::DELETE, foreign, Some(APP), None).await.0, StatusCode::NOT_FOUND);

        assert_eq!(call(Method::DELETE, one, Some(APP), None).await.0, StatusCode::NO_CONTENT);
        // One passkey was removable because another remained; now it is the last method.
        assert_eq!(call(Method::DELETE, two, Some(APP), None).await, (StatusCode::CONFLICT, json!({"detail": "last_method"})));
    }
}
