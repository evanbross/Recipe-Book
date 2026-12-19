//! Who may sign in, and which household a sign-in acts for. Port of
//! `backend/app/services/auth.py` and the identity/method parts of `sign_in_methods.py`.
//!
//! These read user-level tables and invites that can belong to any household, so nothing
//! here is scoped to a tenant. Every function runs on the caller's connection or
//! transaction and never commits: the route does, once it is done.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Connection, PgConnection};

use crate::config::AuthConfig;
use crate::error::{ApiError, is_unique_violation};
use crate::google_oauth::GoogleIdentity;
use crate::wire::utc_timestamp;

pub const PROVIDER_GOOGLE: &str = "google";
pub const ROLE_OWNER: &str = "owner";
pub const ROLE_MEMBER: &str = "member";

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why a sign-in was refused. The code is what the login page shows a message for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    UnverifiedEmail,
    /// The email belongs to a user who signs in another way; link Google from Settings.
    LinkRequired,
    /// Known, but in no household and neither allowlisted nor invited.
    NotInvited,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnverifiedEmail => "unverified_email",
            Self::LinkRequired => "link_required",
            Self::NotInvited => "not_invited",
        }
    }
}

#[derive(Debug)]
pub enum SignInError {
    Refused(Refusal),
    /// The default household is missing: the migrations did not run.
    NoDefaultHousehold(String),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for SignInError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl From<SignInError> for ApiError {
    /// For the routes that answer JSON: a refusal is a 403 with the code as the detail.
    fn from(error: SignInError) -> Self {
        match error {
            SignInError::Refused(refusal) => ApiError::forbidden(refusal.code()),
            SignInError::NoDefaultHousehold(_) => ApiError::Database(sqlx::Error::RowNotFound),
            SignInError::Database(error) => ApiError::Database(error),
        }
    }
}

/// How many sign-in methods a user has: password, passkeys and linked accounts. The one
/// place that counts them, so every "can't remove the last one" check agrees.
pub async fn count_methods(connection: &mut PgConnection, user_id: i32) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM password_credentials WHERE user_id = $1) \
              + (SELECT count(*) FROM webauthn_credentials WHERE user_id = $1) \
              + (SELECT count(*) FROM user_identities WHERE user_id = $1)",
    )
    .bind(user_id)
    .fetch_one(connection)
    .await
}

/// True when the user has a method besides the one being removed. Locks the user row first, so two removals racing from two tabs can't both
/// see "2 methods" and together leave zero.
pub async fn has_another_method(connection: &mut PgConnection, user_id: i32) -> Result<bool, sqlx::Error> {
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE").bind(user_id).fetch_optional(&mut *connection).await?;
    Ok(count_methods(connection, user_id).await? > 1)
}

// ai: claude-sonnet-5-5 | 2026-12-18
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct PasskeyOut {
    id: i32,
    name: String,
    #[serde(serialize_with = "utc_timestamp")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "optional_utc")]
    last_used_at: Option<DateTime<Utc>>,
    backed_up: bool,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct LinkedGoogleOut {
    id: i32,
    email: String,
    #[serde(serialize_with = "utc_timestamp")]
    created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct SignInMethodsOut {
    has_password: bool,
    passkeys: Vec<PasskeyOut>,
    google: Vec<LinkedGoogleOut>,
    #[serde(serialize_with = "utc_timestamp")]
    reauth_valid_until: DateTime<Utc>,
}

fn optional_utc<S: serde::Serializer>(value: &Option<DateTime<Utc>>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => utc_timestamp(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// `MethodSummary.methods_for`.
pub async fn methods_for(
    connection: &mut PgConnection,
    user_id: i32,
    reauth_valid_until: DateTime<Utc>,
) -> Result<SignInMethodsOut, sqlx::Error> {
    let has_password: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM password_credentials WHERE user_id = $1)")
        .bind(user_id)
        .fetch_one(&mut *connection)
        .await?;
    let passkeys = sqlx::query_as(
        "SELECT id, name, created_at, last_used_at, backed_up FROM webauthn_credentials \
         WHERE user_id = $1 ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(&mut *connection)
    .await?;
    let google = sqlx::query_as(
        "SELECT id, email, created_at FROM user_identities WHERE user_id = $1 AND provider = $2 ORDER BY id",
    )
    .bind(user_id)
    .bind(PROVIDER_GOOGLE)
    .fetch_all(connection)
    .await?;
    Ok(SignInMethodsOut { has_password, passkeys, google, reauth_valid_until })
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Inserts and lets the unique constraint arbitrate, rather than SELECT-then-INSERT: two
/// callbacks for the same Google account can arrive together. A savepoint keeps the failed
/// insert from poisoning the caller's transaction. `Err` with a unique violation means
/// `(google, subject)` is already taken.
async fn insert_google(connection: &mut PgConnection, user_id: i32, identity: &GoogleIdentity) -> Result<i32, sqlx::Error> {
    let mut savepoint = connection.begin().await?;
    let id = sqlx::query_scalar(
        "INSERT INTO user_identities (user_id, provider, subject, email, created_at) \
         VALUES ($1, $2, $3, $4, now()) RETURNING id",
    )
    .bind(user_id)
    .bind(PROVIDER_GOOGLE)
    .bind(&identity.subject)
    .bind(&identity.email)
    .fetch_one(&mut *savepoint)
    .await?;
    savepoint.commit().await?;
    Ok(id)
}

/// The Google account is already linked, to this user or someone else.
#[derive(Debug)]
pub enum LinkError {
    AlreadyLinked,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for LinkError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

pub async fn link_google(connection: &mut PgConnection, user_id: i32, identity: &GoogleIdentity) -> Result<i32, LinkError> {
    match insert_google(connection, user_id, identity).await {
        Ok(id) => Ok(id),
        Err(error) if is_unique_violation(&error) => Err(LinkError::AlreadyLinked),
        Err(error) => Err(error.into()),
    }
}

/// Removes a linked account. `Ok(None)`: no such identity on this user (someone else's row
/// is reported the same way). `Ok(Some(false))`: it is the user's last method.
pub async fn unlink_identity(connection: &mut PgConnection, user_id: i32, identity_id: i32) -> Result<Option<bool>, sqlx::Error> {
    let owned: Option<i32> = sqlx::query_scalar("SELECT id FROM user_identities WHERE id = $1 AND user_id = $2")
        .bind(identity_id)
        .bind(user_id)
        .fetch_optional(&mut *connection)
        .await?;
    if owned.is_none() {
        return Ok(None);
    }
    if !has_another_method(&mut *connection, user_id).await? {
        return Ok(Some(false));
    }
    sqlx::query("DELETE FROM user_identities WHERE id = $1").bind(identity_id).execute(connection).await?;
    Ok(Some(true))
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The user this Google account signs in as, or `None` for someone new.
///
/// A user created by the earlier Google flow has no stored subject. If the verified email
/// matches such a user, and they have no other methods, adopt them (store the identity).
/// Any other email match must link from Settings.
async fn user_for_google(connection: &mut PgConnection, identity: &GoogleIdentity) -> Result<Option<i32>, SignInError> {
    let linked: Option<i32> = sqlx::query_scalar(
        "SELECT u.id FROM users u JOIN user_identities i ON i.user_id = u.id \
         WHERE i.provider = $1 AND i.subject = $2",
    )
    .bind(PROVIDER_GOOGLE)
    .bind(&identity.subject)
    .fetch_optional(&mut *connection)
    .await?;
    if linked.is_some() {
        return Ok(linked);
    }
    let by_email: Option<i32> = sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
        .bind(&identity.email)
        .fetch_optional(&mut *connection)
        .await?;
    let Some(user_id) = by_email else {
        return Ok(None);
    };
    if !identity.email_verified || count_methods(&mut *connection, user_id).await? > 0 {
        return Err(SignInError::Refused(Refusal::LinkRequired));
    }
    insert_google(connection, user_id, identity).await?;
    tracing::info!("Adopted legacy Google user {user_id} by its verified email.");
    Ok(Some(user_id))
}

// ai: claude-sonnet-5-5 | 2026-12-18
async fn create_google_user(connection: &mut PgConnection, identity: &GoogleIdentity) -> Result<i32, SignInError> {
    // Insert and handle the unique-email race, rather than SELECT-then-INSERT alone: two
    // sign-ins for the same new account can arrive together.
    let mut savepoint = connection.begin().await?;
    let inserted = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, created_at, email_verified_at) \
         VALUES ($1, $2, now() AT TIME ZONE 'UTC', now()) RETURNING id",
    )
    .bind(&identity.email)
    .bind(&identity.name)
    .fetch_one(&mut *savepoint)
    .await;
    match inserted {
        Ok(user_id) => {
            savepoint.commit().await?;
            insert_google(connection, user_id, identity).await?;
            tracing::info!("Created user {user_id} for a first sign-in.");
            Ok(user_id)
        }
        Err(error) if is_unique_violation(&error) => {
            savepoint.rollback().await?;
            // The other sign-in won. If it was this same Google account, it has stored the
            // identity: sign in as that user. Otherwise refuse.
            match user_for_google(connection, identity).await? {
                Some(user_id) => Ok(user_id),
                None => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

async fn may_join(connection: &mut PgConnection, config: &AuthConfig, email: &str) -> Result<bool, sqlx::Error> {
    if config.allowed_emails.contains(email) {
        return Ok(true);
    }
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tenant_invites WHERE email = $1)")
        .bind(email)
        .fetch_one(connection)
        .await
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Google: `(user_id, tenant_id)` for the household this sign-in acts for. The caller commits.
pub async fn sign_in(connection: &mut PgConnection, config: &AuthConfig, identity: &GoogleIdentity) -> Result<(i32, i32), SignInError> {
    if !identity.email_verified {
        return Err(SignInError::Refused(Refusal::UnverifiedEmail));
    }
    let user_id = match user_for_google(connection, identity).await? {
        Some(user_id) => {
            if let Some(name) = identity.name.as_deref().filter(|name| !name.is_empty()) {
                sqlx::query("UPDATE users SET display_name = $1 WHERE id = $2 AND (display_name IS NULL OR display_name = '')")
                    .bind(name)
                    .bind(user_id)
                    .execute(&mut *connection)
                    .await?;
            }
            user_id
        }
        None => {
            if !may_join(connection, config, &identity.email).await? {
                return Err(SignInError::Refused(Refusal::NotInvited));
            }
            create_google_user(connection, identity).await?
        }
    };
    let tenant_id = resolve_household(connection, config, user_id, &identity.email).await?;
    Ok((user_id, tenant_id))
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Accepts pending invites for the email, places an allowlisted newcomer in the default
/// household, and returns the household this sign-in acts for. Refuses with `NotInvited`
/// if the user belongs to none.
pub async fn resolve_household(
    connection: &mut PgConnection,
    config: &AuthConfig,
    user_id: i32,
    email_for_invites: &str,
) -> Result<i32, SignInError> {
    let invites: Vec<(i32, i32)> = sqlx::query_as("SELECT id, tenant_id FROM tenant_invites WHERE email = $1")
        .bind(email_for_invites)
        .fetch_all(&mut *connection)
        .await?;
    let mut member_of: HashSet<i32> = sqlx::query_scalar("SELECT tenant_id FROM tenant_memberships WHERE user_id = $1")
        .bind(user_id)
        .fetch_all(&mut *connection)
        .await?
        .into_iter()
        .collect();
    for (invite_id, tenant_id) in invites {
        if member_of.insert(tenant_id) {
            add_membership(connection, tenant_id, user_id, ROLE_MEMBER).await?;
            tracing::info!("User {user_id} accepted the invite to household {tenant_id}.");
        }
        sqlx::query("DELETE FROM tenant_invites WHERE id = $1").bind(invite_id).execute(&mut *connection).await?;
    }

    if member_of.is_empty() && config.allowed_emails.contains(email_for_invites) {
        let default_id: i32 = sqlx::query_scalar("SELECT id FROM tenants WHERE slug = $1")
            .bind(&config.default_tenant_slug)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or_else(|| {
                SignInError::NoDefaultHousehold(format!(
                    "Default household '{}' does not exist; run the migrations.",
                    config.default_tenant_slug
                ))
            })?;
        let has_owner: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tenant_memberships WHERE tenant_id = $1 AND role = $2)",
        )
        .bind(default_id)
        .bind(ROLE_OWNER)
        .fetch_one(&mut *connection)
        .await?;
        let role = if has_owner { ROLE_MEMBER } else { ROLE_OWNER };
        add_membership(connection, default_id, user_id, role).await?;
        tracing::info!("Allowlisted user {user_id} joined the default household as {role}.");
    }

    // The oldest membership is the household a sign-in acts for. Switching between several
    // households is not built yet.
    let tenant_id: Option<i32> = sqlx::query_scalar(
        "SELECT tenant_id FROM tenant_memberships WHERE user_id = $1 ORDER BY created_at, tenant_id LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(connection)
    .await?;
    // A user removed from every household, with no invite and not allowlisted.
    tenant_id.ok_or(SignInError::Refused(Refusal::NotInvited))
}

async fn add_membership(connection: &mut PgConnection, tenant_id: i32, user_id: i32, role: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tenant_memberships (tenant_id, user_id, role, created_at) \
         VALUES ($1, $2, $3, now() AT TIME ZONE 'UTC')",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(role)
    .execute(connection)
    .await?;
    Ok(())
}
