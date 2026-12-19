use std::sync::LazyLock;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, OwnerContext, TenantId};
use crate::error::{ApiError, FieldIssue, is_unique_violation};
use crate::extract::{ValidJson, ValidPath};
use crate::wire::utc_timestamp;

/// `EmailAddress` in backend/app/schemas.py: `max_length=320` and this pattern.
const EMAIL_MAX_CHARS: usize = 320;
const EMAIL_PATTERN: &str = r"^[^@\s]+@[^@\s]+\.[^@\s]+$";

static EMAIL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(EMAIL_PATTERN).expect("EMAIL_PATTERN is a valid regex"));

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct HouseholdMemberOut {
    user_id: i32,
    email: String,
    display_name: Option<String>,
    role: String,
}

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct HouseholdInviteOut {
    id: i32,
    email: String,
    #[serde(serialize_with = "utc_timestamp")]
    created_at: DateTime<Utc>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug, Serialize)]
pub struct HouseholdOut {
    id: i32,
    name: String,
    members: Vec<HouseholdMemberOut>,
    invites: Vec<HouseholdInviteOut>,
}

/// Why an invite was refused.
enum InviteRefusal {
    AlreadyMember,
    AlreadyInvited,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct HouseholdRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> HouseholdRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// The household with its members (oldest membership first) and pending invites.
    pub async fn overview(&self, tenant: TenantId) -> Result<Option<HouseholdOut>, sqlx::Error> {
        let Some((id, name)): Option<(i32, String)> =
            sqlx::query_as("SELECT id, name FROM tenants WHERE id = $1")
                .bind(tenant.0)
                .fetch_optional(self.pool)
                .await?
        else {
            return Ok(None);
        };
        let members = sqlx::query_as(
            "SELECT u.id AS user_id, u.email, u.display_name, m.role \
             FROM users u JOIN tenant_memberships m ON m.user_id = u.id \
             WHERE m.tenant_id = $1 ORDER BY m.created_at, u.id",
        )
        .bind(tenant.0)
        .fetch_all(self.pool)
        .await?;
        let invites = sqlx::query_as(
            "SELECT id, email, created_at FROM tenant_invites WHERE tenant_id = $1 ORDER BY created_at, id",
        )
        .bind(tenant.0)
        .fetch_all(self.pool)
        .await?;
        Ok(Some(HouseholdOut { id, name, members, invites }))
    }

    /// `email` is already stripped and lower-cased. The unique constraint on
    /// (household, email) is what refuses a second invite, so two racing requests can't both win.
    async fn invite(
        &self,
        tenant: TenantId,
        email: &str,
        invited_by: i32,
    ) -> Result<Result<HouseholdInviteOut, InviteRefusal>, sqlx::Error> {
        let already_member: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM users u JOIN tenant_memberships m ON m.user_id = u.id \
             WHERE m.tenant_id = $1 AND u.email = $2)",
        )
        .bind(tenant.0)
        .bind(email)
        .fetch_one(self.pool)
        .await?;
        if already_member {
            return Ok(Err(InviteRefusal::AlreadyMember));
        }
        // `created_at` has a Python-side default only, so it is set here.
        let inserted = sqlx::query_as(
            "INSERT INTO tenant_invites (tenant_id, email, invited_by_user_id, created_at) \
             VALUES ($1, $2, $3, now()) RETURNING id, email, created_at",
        )
        .bind(tenant.0)
        .bind(email)
        .bind(invited_by)
        .fetch_one(self.pool)
        .await;
        match inserted {
            Ok(invite) => Ok(Ok(invite)),
            Err(error) if is_unique_violation(&error) => Ok(Err(InviteRefusal::AlreadyInvited)),
            Err(error) => Err(error),
        }
    }

    pub async fn revoke_invite(&self, tenant: TenantId, invite_id: i32) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("DELETE FROM tenant_invites WHERE id = $1 AND tenant_id = $2")
            .bind(invite_id)
            .bind(tenant.0)
            .execute(self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Removes the membership and ends that user's sessions in this household, as one
    /// transaction so they can't be left signed in to a household they no longer belong to.
    /// False if they weren't a member.
    pub async fn remove_member(&self, tenant: TenantId, user_id: i32) -> Result<bool, sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        let removed = sqlx::query("DELETE FROM tenant_memberships WHERE tenant_id = $1 AND user_id = $2")
            .bind(tenant.0)
            .bind(user_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;
        if removed {
            sqlx::query("DELETE FROM user_sessions WHERE tenant_id = $1 AND user_id = $2")
                .bind(tenant.0)
                .bind(user_id)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(removed)
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn get_household(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<HouseholdOut>, ApiError> {
    // A session joins to a membership of this household, so its row can only be missing if
    // the household was deleted mid-request: report it as the server error it would be.
    match HouseholdRepository::new(&state.pool).overview(auth.tenant_id).await? {
        Some(household) => Ok(Json(household)),
        None => Err(ApiError::Database(sqlx::Error::RowNotFound)),
    }
}

#[derive(Deserialize)]
pub struct InviteCreate {
    email: String,
}

/// An email as `EmailAddress` normalizes and checks it: stripped, lower-cased, then at most
/// 320 characters and matching the address pattern. `field` names it in a 422.
pub(crate) fn normalized_email_field(raw: &str, field: &str) -> Result<String, ApiError> {
    let email = raw.trim().to_lowercase();
    if email.chars().count() > EMAIL_MAX_CHARS {
        return Err(ApiError::invalid_field(field, "String should have at most 320 characters"));
    }
    if !EMAIL_REGEX.is_match(&email) {
        return Err(ApiError::Validation(vec![FieldIssue::body_field(
            field,
            format!("String should match pattern '{EMAIL_PATTERN}'"),
        )]));
    }
    Ok(email)
}

pub(crate) fn normalized_email(raw: &str) -> Result<String, ApiError> {
    normalized_email_field(raw, "email")
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn create_invite(
    State(state): State<AppState>,
    OwnerContext(auth): OwnerContext,
    ValidJson(payload): ValidJson<InviteCreate>,
) -> Result<(StatusCode, Json<HouseholdInviteOut>), ApiError> {
    let email = normalized_email(&payload.email)?;
    match HouseholdRepository::new(&state.pool).invite(auth.tenant_id, &email, auth.user_id).await? {
        Ok(invite) => Ok((StatusCode::CREATED, Json(invite))),
        Err(InviteRefusal::AlreadyMember) => Err(ApiError::conflict("That person is already in this household.")),
        Err(InviteRefusal::AlreadyInvited) => Err(ApiError::conflict("That email has already been invited.")),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn revoke_invite(
    State(state): State<AppState>,
    OwnerContext(auth): OwnerContext,
    ValidPath(invite_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    if HouseholdRepository::new(&state.pool).revoke_invite(auth.tenant_id, invite_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("Invite not found."))
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn remove_member(
    State(state): State<AppState>,
    OwnerContext(auth): OwnerContext,
    ValidPath(user_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    if user_id == auth.user_id {
        return Err(ApiError::bad_request("You can't remove yourself."));
    }
    if HouseholdRepository::new(&state.pool).remove_member(auth.tenant_id, user_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("Member not found."))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use super::normalized_email;
    use crate::test_support::{TestDatabase, get, send};

    #[test]
    fn normalizes_and_checks_emails_like_the_python_schema() {
        assert_eq!(normalized_email("  Ann@Example.COM ").unwrap(), "ann@example.com");
        for bad in ["", "ann", "ann@example", "a nn@example.com", "@example.com", &format!("{}@x.co", "a".repeat(320))] {
            assert!(normalized_email(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn shows_the_household_with_members_and_invites() {
        let database = TestDatabase::fresh().await;
        let owner = database.signed_in("ours", true).await;
        let guest = database.member(owner.tenant_id, "guest@example.com").await;
        database.signed_in("theirs", true).await;
        let app = database.app();

        let (status, body) = get(&app, "/household", Some(&owner.token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["name"], json!("ours"));
        let members: Vec<_> = body["members"].as_array().unwrap().iter().map(|m| m["user_id"].clone()).collect();
        assert_eq!(members, [json!(owner.user_id), json!(guest)]);
        assert_eq!(body["members"][0]["role"], "owner");
        assert_eq!(body["members"][1]["role"], "member");
        assert_eq!(body["invites"], json!([]));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn the_owner_invites_and_revokes_and_nobody_else_can() {
        let database = TestDatabase::fresh().await;
        let owner = database.signed_in("ours", true).await;
        let guest_id = database.member(owner.tenant_id, "guest@example.com").await;
        database.session("guest-token", guest_id, owner.tenant_id, 3600).await;
        let other = database.signed_in("theirs", true).await;
        let app = database.app();
        let invites = "/household/invites";
        let body = |email: &str| Some(json!({"email": email}));

        let (status, created) =
            send(&app, Method::POST, invites, Some(&owner.token), None, body("  New@Example.com ")).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["email"], "new@example.com");
        assert!(created["created_at"].as_str().unwrap().ends_with('Z'));

        let (status, dup) = send(&app, Method::POST, invites, Some(&owner.token), None, body("new@example.com")).await;
        assert_eq!((status, dup), (StatusCode::CONFLICT, json!({"detail": "That email has already been invited."})));
        let (status, dup) =
            send(&app, Method::POST, invites, Some(&owner.token), None, body("Guest@example.com")).await;
        assert_eq!((status, dup), (StatusCode::CONFLICT, json!({"detail": "That person is already in this household."})));
        let (status, _) = send(&app, Method::POST, invites, Some(&owner.token), None, body("nope")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // A plain member is refused, whatever the verb.
        let forbidden = json!({"detail": "Only the household owner can do that."});
        for (method, path, request_body) in [
            (Method::POST, invites.to_owned(), body("x@example.com")),
            (Method::DELETE, format!("/household/invites/{}", created["id"]), None),
            (Method::DELETE, format!("/household/members/{}", owner.user_id), None),
        ] {
            let (status, found) = send(&app, method.clone(), &path, Some("guest-token"), None, request_body).await;
            assert_eq!((status, found), (StatusCode::FORBIDDEN, forbidden.clone()), "{method} {path}");
        }

        // Another household's owner can neither see nor revoke it.
        let theirs = format!("/household/invites/{}", created["id"]);
        let (status, _) = send(&app, Method::DELETE, &theirs, Some(&other.token), None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, household) = get(&app, "/household", Some(&owner.token)).await;
        assert_eq!(household["invites"].as_array().unwrap().len(), 1);

        let (status, _) = send(&app, Method::DELETE, &theirs, Some(&owner.token), None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, found) = send(&app, Method::DELETE, &theirs, Some(&owner.token), None, None).await;
        assert_eq!((status, found), (StatusCode::NOT_FOUND, json!({"detail": "Invite not found."})));
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn removing_a_member_ends_their_sessions_in_that_household_only() {
        let database = TestDatabase::fresh().await;
        let owner = database.signed_in("ours", true).await;
        let guest_id = database.member(owner.tenant_id, "guest@example.com").await;
        database.session("guest-token", guest_id, owner.tenant_id, 3600).await;
        let elsewhere = database.household("elsewhere").await;
        database.add_membership(elsewhere, guest_id).await;
        database.session("guest-elsewhere", guest_id, elsewhere, 3600).await;
        let app = database.app();
        let removal = format!("/household/members/{guest_id}");

        let (status, found) = send(&app, Method::DELETE, &format!("/household/members/{}", owner.user_id), Some(&owner.token), None, None).await;
        assert_eq!((status, found), (StatusCode::BAD_REQUEST, json!({"detail": "You can't remove yourself."})));
        let (status, found) = send(&app, Method::DELETE, "/household/members/999999", Some(&owner.token), None, None).await;
        assert_eq!((status, found), (StatusCode::NOT_FOUND, json!({"detail": "Member not found."})));

        let (status, _) = send(&app, Method::DELETE, &removal, Some(&owner.token), None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = get(&app, "/tags/categories", Some("guest-token")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "the removed member's session here is gone");
        let (status, _) = get(&app, "/tags/categories", Some("guest-elsewhere")).await;
        assert_eq!(status, StatusCode::OK, "their other household is untouched");
        let (_, household) = get(&app, "/household", Some(&owner.token)).await;
        assert_eq!(household["members"].as_array().unwrap().len(), 1);

        // Their session row is really gone, not just hidden by the missing membership: if
        // they are added back later, the old cookie must not come back to life.
        database.add_membership(owner.tenant_id, guest_id).await;
        let (status, _) = get(&app, "/tags/categories", Some("guest-token")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a removed member's old session stays dead");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn every_household_route_needs_a_session() {
        let database = TestDatabase::fresh().await;
        let app = database.app();

        for (method, path) in [
            (Method::GET, "/household"),
            (Method::POST, "/household/invites"),
            (Method::DELETE, "/household/invites/1"),
            (Method::DELETE, "/household/members/1"),
        ] {
            let (status, _) = send(&app, method.clone(), path, None, None, Some(json!({"email": "a@b.co"}))).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }
}
