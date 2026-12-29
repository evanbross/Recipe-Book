# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
# ai: claude-opus-5-5 | 2026-11-16
"""
Households, the people in them and how they sign in: the tables behind multi-tenancy.
A tenant is a household, and every household-owned row carries tenant_id.

These models describe the schema for Alembic. The application is the Rust API
(backend-rust), which filters every household-owned query by tenant_id itself.
"""
from datetime import datetime, timezone

from sqlalchemy import (
    BigInteger, Boolean, DateTime, ForeignKey, Index, LargeBinary, String, UniqueConstraint, func, text,
)
from sqlalchemy.dialects.postgresql import JSONB
from sqlalchemy.orm import Mapped, mapped_column

from app.database.database import Base

# ai: claude-sonnet-5-6 | 2026-12-28
# The column default of user_sessions.auth_method.
AUTH_METHOD_GOOGLE = "google"


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


class Tenant(Base):
    """A household: the unit that owns recipes, tags, settings and email state."""
    __tablename__ = "tenants"

    id: Mapped[int] = mapped_column(primary_key=True)
    name: Mapped[str] = mapped_column(String(200))
    slug: Mapped[str] = mapped_column(String(100), unique=True)
    created_at: Mapped[datetime] = mapped_column(DateTime, default=_utcnow)


class User(Base):
    """A person who can sign in. Belongs to households through TenantMembership."""
    __tablename__ = "users"

    id: Mapped[int] = mapped_column(primary_key=True)
    email: Mapped[str] = mapped_column(String(320), unique=True)   # stored lower-cased
    display_name: Mapped[str | None] = mapped_column(String(200))
    created_at: Mapped[datetime] = mapped_column(DateTime, default=_utcnow)
    # ai: claude-opus-5-5 | 2026-11-19
    # When the user proved they own the email address (Google said so, or they
    # followed a verification link). Password sign-in requires it.
    email_verified_at: Mapped[datetime | None] = mapped_column(DateTime(timezone=True))
    # Random 32 bytes passkeys know the account by; created with the first passkey.
    # Never the numeric id, which would leak account order to the authenticator.
    webauthn_user_handle: Mapped[bytes | None] = mapped_column(LargeBinary, unique=True)


class TenantMembership(Base):
    """User <-> household, with the user's role in that household."""
    __tablename__ = "tenant_memberships"

    tenant_id: Mapped[int] = mapped_column(ForeignKey("tenants.id", ondelete="CASCADE"), primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), primary_key=True, index=True)
    role: Mapped[str] = mapped_column(String(20), default="member")   # "owner" | "member"
    created_at: Mapped[datetime] = mapped_column(DateTime, default=_utcnow)


# ai: claude-opus-5-5 | 2026-11-17
class UserSession(Base):
    """A signed-in browser. The cookie holds a random token; only its SHA-256
    is stored, so a database leak doesn't hand out live sessions."""
    __tablename__ = "user_sessions"

    id: Mapped[int] = mapped_column(primary_key=True)
    token_hash: Mapped[str] = mapped_column(String(64), unique=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), index=True)
    # The household this session acts for. Not TenantScoped: it is looked up
    # before the request knows its household.
    tenant_id: Mapped[int] = mapped_column(ForeignKey("tenants.id", ondelete="CASCADE"), index=True)
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)
    expires_at: Mapped[datetime] = mapped_column(DateTime(timezone=True))
    # ai: claude-opus-5-5 | 2026-11-19
    # How this session signed in ("password" | "passkey" | "google"), and when it
    # last proved who the user is. Changing sign-in methods needs a recent proof.
    auth_method: Mapped[str] = mapped_column(String(20), server_default=AUTH_METHOD_GOOGLE)
    authenticated_at: Mapped[datetime] = mapped_column(
        DateTime(timezone=True), default=_utcnow, server_default=func.now(),
    )


# ai: claude-opus-5-5 | 2026-11-19
class UserIdentity(Base):
    """An outside account (Google today) linked to a user, found by the provider's
    stable subject id, never by email."""
    __tablename__ = "user_identities"
    __table_args__ = (UniqueConstraint("provider", "subject", name="user_identities_provider_subject_key"),)

    id: Mapped[int] = mapped_column(primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), index=True)
    provider: Mapped[str] = mapped_column(String(20))
    subject: Mapped[str] = mapped_column(String(255))
    email: Mapped[str] = mapped_column(String(320))   # at link time, lower-cased; display only
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)


# ai: claude-opus-5-5 | 2026-11-19
class PasswordCredential(Base):
    """A user's one password, as an argon2id hash."""
    __tablename__ = "password_credentials"

    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), primary_key=True)
    password_hash: Mapped[str] = mapped_column(String(255))
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)
    updated_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow, onupdate=_utcnow)


# ai: claude-opus-5-5 | 2026-11-19
class WebAuthnCredential(Base):
    """A passkey: the public half of a key pair held by the user's authenticator."""
    __tablename__ = "webauthn_credentials"

    id: Mapped[int] = mapped_column(primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"), index=True)
    credential_id: Mapped[bytes] = mapped_column(LargeBinary, unique=True)
    public_key: Mapped[bytes] = mapped_column(LargeBinary)
    sign_count: Mapped[int] = mapped_column(BigInteger)
    transports: Mapped[list[str]] = mapped_column(JSONB, default=list, server_default=text("'[]'::jsonb"))
    name: Mapped[str] = mapped_column(String(100))
    backed_up: Mapped[bool] = mapped_column(Boolean)
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)
    last_used_at: Mapped[datetime | None] = mapped_column(DateTime(timezone=True))


# ai: claude-opus-5-5 | 2026-11-19
class EmailToken(Base):
    """A single-use link sent by email (verify a new account, reset a password).
    Only the SHA-256 of the token is stored; the raw token exists only in the email."""
    __tablename__ = "email_tokens"

    id: Mapped[int] = mapped_column(primary_key=True)
    token_hash: Mapped[str] = mapped_column(String(64), unique=True)
    purpose: Mapped[str] = mapped_column(String(20))   # EMAIL_TOKEN_REGISTER | EMAIL_TOKEN_PASSWORD_RESET
    email: Mapped[str] = mapped_column(String(320), index=True)   # lower-cased
    # Set for password resets; NULL for registrations (the user doesn't exist yet).
    user_id: Mapped[int | None] = mapped_column(ForeignKey("users.id", ondelete="CASCADE"))
    # Registration only: what was chosen at sign-up, so it needn't be typed again.
    password_hash: Mapped[str | None] = mapped_column(String(255))
    display_name: Mapped[str | None] = mapped_column(String(200))
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)
    expires_at: Mapped[datetime] = mapped_column(DateTime(timezone=True))
    used_at: Mapped[datetime | None] = mapped_column(DateTime(timezone=True))


# ai: claude-opus-5-5 | 2026-11-19
class LoginAttempt(Base):
    """One password sign-in attempt, for throttling. Recorded for unknown
    addresses too, so the throttle doesn't reveal which addresses have accounts."""
    __tablename__ = "login_attempts"
    __table_args__ = (Index("ix_login_attempts_email_created_at", "email", "created_at"),)

    id: Mapped[int] = mapped_column(BigInteger, primary_key=True)
    email: Mapped[str] = mapped_column(String(320))   # lower-cased
    succeeded: Mapped[bool] = mapped_column(Boolean)
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)


class TenantScoped:
    """Mixin for household-owned tables. Not indexed here: each table indexes
    tenant_id itself, or leads a composite unique/PK with it, so no table gets
    a redundant second index."""

    tenant_id: Mapped[int] = mapped_column(ForeignKey("tenants.id", ondelete="CASCADE"))


# ai: claude-opus-5-5 | 2026-11-17
class TenantInvite(TenantScoped, Base):
    """An email invited to join a household. Accepted (and deleted) the next
    time that email signs in with Google."""
    __tablename__ = "tenant_invites"
    __table_args__ = (UniqueConstraint("tenant_id", "email", name="tenant_invites_tenant_email_key"),)

    id: Mapped[int] = mapped_column(primary_key=True)
    email: Mapped[str] = mapped_column(String(320), index=True)   # stored lower-cased
    invited_by_user_id: Mapped[int | None] = mapped_column(ForeignKey("users.id", ondelete="SET NULL"))
    created_at: Mapped[datetime] = mapped_column(DateTime(timezone=True), default=_utcnow)
