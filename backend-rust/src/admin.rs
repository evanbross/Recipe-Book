//! Server-administrator routes: the outbound SMTP relay, and the development purge of a
//! household's recipes. Port of backend/app/routes/admin.py and `purge_all_recipes` in
//! backend/app/main.py.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::auth::{AuthContext, OwnerContext, require_app_origin, require_recent_auth};
use crate::error::{ApiError, FieldIssue};
use crate::extract::ValidJson;
use crate::households::normalized_email_field;
use crate::mail::send_email;
use crate::system_settings::{self, SettingsError, SmtpSettingsView, SmtpUpdate};

/// `require_admin`: only a server administrator may touch global infrastructure settings.
fn require_admin(auth: &AuthContext) -> Result<(), ApiError> {
    if !auth.is_admin {
        return Err(ApiError::forbidden("admin_required"));
    }
    Ok(())
}

fn settings_failure(error: SettingsError) -> ApiError {
    match error {
        SettingsError::Database(error) => error.into(),
        SettingsError::Unreadable(why) => {
            tracing::error!("{why}");
            ApiError::Database(sqlx::Error::RowNotFound)
        }
    }
}

pub async fn get_smtp_settings(State(state): State<AppState>, auth: AuthContext) -> Result<Json<SmtpSettingsView>, ApiError> {
    require_admin(&auth)?;
    let mut connection = state.pool.acquire().await?;
    Ok(Json(system_settings::view(&mut connection, &state.config.mail).await.map_err(settings_failure)?))
}

#[derive(Deserialize)]
pub struct SmtpSettingsBody {
    host: String,
    port: i64,
    #[serde(default)]
    user: String,
    password: Option<String>,
    #[serde(default = "tls_by_default")]
    use_tls: bool,
    from_address: String,
}

fn tls_by_default() -> bool {
    true
}

/// `SmtpSettingsUpdate`: the host and user stripped, lengths and the port range checked.
fn validated(body: SmtpSettingsBody) -> Result<SmtpUpdate, ApiError> {
    let issue = |field: &str, message: &str| ApiError::Validation(vec![FieldIssue::body_field(field, message)]);
    let host = body.host.trim().to_owned();
    if host.is_empty() {
        return Err(issue("host", "String should have at least 1 character"));
    }
    if host.chars().count() > 255 {
        return Err(issue("host", "String should have at most 255 characters"));
    }
    let port = u16::try_from(body.port).ok().filter(|port| *port >= 1).ok_or_else(|| {
        issue(
            "port",
            if body.port < 1 { "Input should be greater than or equal to 1" } else { "Input should be less than or equal to 65535" },
        )
    })?;
    let user = body.user.trim().to_owned();
    if user.chars().count() > 320 {
        return Err(issue("user", "String should have at most 320 characters"));
    }
    if body.password.as_ref().is_some_and(|password| password.chars().count() > 1024) {
        return Err(issue("password", "String should have at most 1024 characters"));
    }
    Ok(SmtpUpdate {
        host,
        port,
        user,
        password: body.password,
        use_tls: body.use_tls,
        from_address: normalized_email_field(&body.from_address, "from_address")?,
    })
}

// ai: claude-sonnet-5-5 | 2026-12-18
pub async fn update_smtp_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth: AuthContext,
    ValidJson(body): ValidJson<SmtpSettingsBody>,
) -> Result<Json<SmtpSettingsView>, ApiError> {
    // The order Python's dependencies run in: origin, then a recent proof, then admin.
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    require_admin(&auth)?;
    let update = validated(body)?;
    let mut transaction = state.pool.begin().await?;
    let view = system_settings::save(&mut transaction, &state.config.mail, update).await.map_err(settings_failure)?;
    transaction.commit().await?;
    Ok(Json(view))
}

/// Sends a test message to the administrator's own address through the saved relay.
pub async fn test_smtp_settings(State(state): State<AppState>, headers: HeaderMap, auth: AuthContext) -> Result<StatusCode, ApiError> {
    require_app_origin(&headers, &state.config.auth)?;
    require_recent_auth(&auth, &state.config.auth)?;
    require_admin(&auth)?;
    // Read what's needed, release the connection, then wait on the relay.
    let (relay, to) = {
        let mut connection = state.pool.acquire().await?;
        let to: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1").bind(auth.user_id).fetch_one(&mut *connection).await?;
        (system_settings::effective_config(&mut connection, &state.config.mail).await.map_err(settings_failure)?, to)
    };
    send_email(&relay, &to, "RecipeBox SMTP test", "Your RecipeBox outgoing mail configuration works.")
        .await
        .map_err(|_| ApiError::Detail(StatusCode::BAD_GATEWAY, "email_failed".to_owned()))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct PurgeOut {
    deleted_recipes: u64,
    deleted_image_sets: u64,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Deletes every recipe of the requesting household, and its stored images. Tags are
/// preserved. Intended for development resets; use with care. An image that can't be removed
/// is logged and skipped, like the Python version, so a flaky store can't block the reset.
pub async fn purge_recipes(State(state): State<AppState>, OwnerContext(auth): OwnerContext) -> Result<Json<PurgeOut>, ApiError> {
    let with_images: Vec<(i32, String, Option<String>)> =
        sqlx::query_as("SELECT id, image_key, thumbnail_key FROM recipes WHERE tenant_id = $1 AND image_key IS NOT NULL")
            .bind(auth.tenant_id.0)
            .fetch_all(&state.pool)
            .await?;
    let mut deleted_image_sets = 0;
    for (recipe_id, image_key, thumbnail_key) in &with_images {
        let keys: Vec<&str> = [Some(image_key.as_str()), thumbnail_key.as_deref()].into_iter().flatten().collect();
        match state.storage.delete(&keys).await {
            Ok(()) => deleted_image_sets += 1,
            Err(error) => tracing::warn!("purge: could not delete images for recipe {recipe_id}: {error}"),
        }
    }
    let deleted =
        sqlx::query("DELETE FROM recipes WHERE tenant_id = $1").bind(auth.tenant_id.0).execute(&state.pool).await?.rows_affected();
    tracing::info!("Admin purge: deleted {deleted} recipes, cleaned {deleted_image_sets} image sets.");
    Ok(Json(PurgeOut { deleted_recipes: deleted, deleted_image_sets }))
}

pub fn routes() -> axum::Router<AppState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/admin/smtp", get(get_smtp_settings).put(update_smtp_settings))
        .route("/admin/smtp/test", post(test_smtp_settings))
        .route("/admin/purge-recipes", delete(purge_recipes))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::http::Method;
    use serde_json::{Value, json};

    use super::*;
    use crate::config::{RuntimeConfig, test_auth, test_mail};
    use crate::mail::fake::{Inbox, relay};
    use crate::test_support::{SignedIn, TestDatabase, TestStorage, get, send};

    const APP: &str = "http://recipe-box.localhost";

    struct World {
        db: TestDatabase,
        app: Router,
        admin: SignedIn,
        inbox: Inbox,
        relay_port: u16,
    }

    async fn world() -> World {
        let db = TestDatabase::fresh().await;
        let (relay_port, inbox) = relay(None).await;
        let admin = db.signed_in("admin", true).await;
        let mut state = db.state();
        let mut auth = test_auth();
        auth.admin_emails.insert("admin@example.com".to_owned());
        state.config = Arc::new(RuntimeConfig { auth, mail: test_mail(), ..(*state.config).clone() });
        World { app: crate::app::router(state), db, admin, inbox, relay_port }
    }

    async fn put(world: &World, token: Option<&str>, origin: Option<&str>, body: Value) -> (StatusCode, Value) {
        send(&world.app, Method::PUT, "/admin/smtp", token, origin, Some(body)).await
    }

    fn settings_body(world: &World) -> Value {
        json!({"host": " 127.0.0.1 ", "port": world.relay_port, "user": "", "password": "relay-secret", "use_tls": false, "from_address": "Relay@Example.com"})
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn only_an_administrator_sees_the_settings_and_they_start_from_the_environment() {
        let world = world().await;
        let member = world.db.signed_in("plain", true).await;

        assert_eq!(get(&world.app, "/admin/smtp", None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&world.app, "/admin/smtp", Some(&member.token)).await, (StatusCode::FORBIDDEN, json!({"detail": "admin_required"})));
        let (status, view) = get(&world.app, "/admin/smtp", Some(&world.admin.token)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            view,
            json!({"host": "127.0.0.1", "port": 1, "user": "", "use_tls": false, "from_address": "noreply@recipe-box.local", "password_set": false, "source": "environment"})
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn saving_needs_the_app_origin_a_recent_proof_and_an_administrator_in_that_order() {
        let world = world().await;
        let member = world.db.signed_in("plain", true).await;
        let body = settings_body(&world);

        assert_eq!(put(&world, None, Some(APP), body.clone()).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            put(&world, Some(&member.token), None, body.clone()).await,
            (StatusCode::FORBIDDEN, json!({"detail": "untrusted_origin"}))
        );
        assert_eq!(
            put(&world, Some(&member.token), Some(APP), body.clone()).await,
            (StatusCode::FORBIDDEN, json!({"detail": "admin_required"}))
        );
        sqlx::query("UPDATE user_sessions SET authenticated_at = now() - interval '11 minutes' WHERE user_id = $1")
            .bind(world.admin.user_id)
            .execute(&world.db.pool)
            .await
            .unwrap();
        assert_eq!(
            put(&world, Some(&world.admin.token), Some(APP), body).await,
            (StatusCode::FORBIDDEN, json!({"detail": "reauth_required"}))
        );
        let saved: i64 = sqlx::query_scalar("SELECT count(*) FROM system_settings").fetch_one(&world.db.pool).await.unwrap();
        assert_eq!(saved, 0);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn saved_settings_hide_and_encrypt_the_password_and_a_blank_or_missing_one_means_clear_or_keep() {
        let world = world().await;
        let token = &world.admin.token;

        let (status, view) = put(&world, Some(token), Some(APP), settings_body(&world)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (view["host"].as_str(), view["from_address"].as_str(), view["password_set"].clone(), view["source"].as_str()),
            (Some("127.0.0.1"), Some("relay@example.com"), json!(true), Some("database"))
        );
        assert!(view.get("password").is_none());
        let stored: String =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'smtp'").fetch_one(&world.db.pool).await.unwrap();
        assert!(!stored.contains("relay-secret"), "the password is stored encrypted: {stored}");
        // Saving without a password keeps it; an empty one clears it.
        let mut keep = settings_body(&world);
        keep.as_object_mut().unwrap().remove("password");
        assert_eq!(put(&world, Some(token), Some(APP), keep).await.1["password_set"], true);
        let mut clear = settings_body(&world);
        clear["password"] = json!("");
        assert_eq!(put(&world, Some(token), Some(APP), clear).await.1["password_set"], false);
        assert_eq!(get(&world.app, "/admin/smtp", Some(token)).await.1["source"], "database");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn bad_settings_are_refused_with_the_field_named() {
        let world = world().await;
        let base = settings_body(&world);
        let with = |field: &str, value: Value| {
            let mut body = base.clone();
            body[field] = value;
            body
        };

        for (body, field) in [
            (with("host", json!("   ")), "host"),
            (with("port", json!(0)), "port"),
            (with("port", json!(65536)), "port"),
            (with("from_address", json!("nope")), "from_address"),
            (with("password", json!("x".repeat(1025))), "password"),
        ] {
            let (status, response) = put(&world, Some(&world.admin.token), Some(APP), body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
            assert_eq!(response["detail"][0]["loc"], json!(["body", field]));
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn the_test_message_goes_to_the_admins_own_address_through_the_saved_relay() {
        let world = world().await;
        let token = &world.admin.token;
        let post = || {
            let app = world.app.clone();
            let token = token.clone();
            async move { send(&app, Method::POST, "/admin/smtp/test", Some(&token), Some(APP), None).await }
        };

        // Before anything is saved, the environment's relay (nothing listening) fails.
        assert_eq!(post().await, (StatusCode::BAD_GATEWAY, json!({"detail": "email_failed"})));
        put(&world, Some(token), Some(APP), settings_body(&world)).await;
        let (status, _) = post().await;

        assert_eq!(status, StatusCode::NO_CONTENT);
        let received = world.inbox.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert!(received[0].contains("To: admin@example.com"), "{}", received[0]);
        assert!(received[0].contains("Your RecipeBox outgoing mail configuration works."));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see backend-rust/README.md)"]
    async fn settings_the_python_backend_saved_can_be_read_and_used() {
        let world = world().await;
        let backend = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../backend");
        let secret = test_mail().secret_key().to_owned();
        let Ok(output) = std::process::Command::new("uv")
            .args(["run", "--frozen", "python", "-c"])
            .arg(
                "import sys, json, base64, hashlib; from cryptography.fernet import Fernet; \
                 f = Fernet(base64.urlsafe_b64encode(hashlib.sha256(sys.argv[1].encode()).digest())); \
                 print(json.dumps({'host': '127.0.0.1', 'port': int(sys.argv[2]), 'user': '', \
                 'password': f.encrypt(b'python-secret').decode(), 'use_tls': False, 'from_address': 'py@example.com'}, separators=(',', ':')))",
            )
            .arg(&secret)
            .arg(world.relay_port.to_string())
            .current_dir(backend)
            .output()
        else {
            eprintln!("skipped: uv is not on PATH");
            return;
        };
        let value = String::from_utf8(output.stdout).unwrap();
        assert!(value.contains("\"password\""), "{}", String::from_utf8_lossy(&output.stderr));
        sqlx::query("INSERT INTO system_settings (key, value) VALUES ('smtp', $1)")
            .bind(value.trim())
            .execute(&world.db.pool)
            .await
            .unwrap();

        let (_, view) = get(&world.app, "/admin/smtp", Some(&world.admin.token)).await;
        let sent = send(&world.app, Method::POST, "/admin/smtp/test", Some(&world.admin.token), Some(APP), None).await;

        assert_eq!((view["password_set"].clone(), view["from_address"].as_str()), (json!(true), Some("py@example.com")));
        assert_eq!(sent.0, StatusCode::NO_CONTENT);
        assert!(world.inbox.lock().unwrap()[0].contains("From: py@example.com"));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL and TEST_MINIO_* (see backend-rust/README.md)"]
    async fn purging_deletes_the_owners_recipes_and_images_and_nobody_elses() {
        let database = TestDatabase::fresh().await;
        let storage = TestStorage::fresh().await;
        let mine = database.signed_in("mine", true).await;
        let member = database.signed_in("member", false).await;
        let theirs = database.signed_in("theirs", true).await;
        let with_image = database.recipe(mine.tenant_id, "Has image", None, &[]).await;
        database.recipe(mine.tenant_id, "No image", None, &[]).await;
        let others = database.recipe(theirs.tenant_id, "Not mine", None, &[]).await;
        for (recipe, key, thumb) in [(with_image, "mine/a.jpg", "mine/a-thumb.jpg"), (others, "theirs/b.jpg", "theirs/b-thumb.jpg")] {
            storage.put(key, b"image", "image/jpeg").await;
            storage.put(thumb, b"thumb", "image/jpeg").await;
            sqlx::query("UPDATE recipes SET image_key = $1, thumbnail_key = $2 WHERE id = $3")
                .bind(key)
                .bind(thumb)
                .bind(recipe)
                .execute(&database.pool)
                .await
                .unwrap();
        }
        let app = database.app_with_storage(storage.storage.clone());
        let purge = |token: Option<String>| {
            let app = app.clone();
            async move { send(&app, Method::DELETE, "/admin/purge-recipes", token.as_deref(), None, None).await }
        };

        assert_eq!(purge(None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(purge(Some(member.token.clone())).await.0, StatusCode::FORBIDDEN, "only an owner");
        let (status, body) = purge(Some(mine.token.clone())).await;

        assert_eq!((status, body), (StatusCode::OK, json!({"deleted_recipes": 2, "deleted_image_sets": 1})));
        let left: Vec<String> = sqlx::query_scalar("SELECT title FROM recipes ORDER BY title").fetch_all(&database.pool).await.unwrap();
        assert_eq!(left, ["Not mine"]);
        assert!(!storage.exists("mine/a.jpg").await && !storage.exists("mine/a-thumb.jpg").await);
        assert!(storage.exists("theirs/b.jpg").await && storage.exists("theirs/b-thumb.jpg").await);
        storage.cleanup().await;
    }
}
