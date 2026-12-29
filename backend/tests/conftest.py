import os
from pathlib import Path

import pytest
from alembic import command
from alembic.config import Config
from dotenv import dotenv_values
from sqlalchemy import create_engine, select, text
from sqlalchemy.engine import URL, make_url
from sqlalchemy.orm import sessionmaker

BACKEND_DIR = Path(__file__).resolve().parent.parent


# ai: claude-opus-5-5 | 2026-11-11
def _resolve_test_database_url() -> str:
    """TEST_DATABASE_URL wins if set; otherwise build it from POSTGRES_TEST_* vars.

    Only the POSTGRES_TEST_* keys are read from backend/.env (dotenv_values does
    not touch os.environ), so the real app credentials never enter the test process.
    """
    explicit = os.getenv("TEST_DATABASE_URL")
    if explicit:
        return explicit

    env_file = {
        k: v for k, v in dotenv_values(BACKEND_DIR / ".env").items()
        if k.startswith("POSTGRES_TEST_")
    }

    def _get(key: str) -> str | None:
        return os.getenv(key) or env_file.get(key)

    host, db, user = _get("POSTGRES_TEST_HOST"), _get("POSTGRES_TEST_DB"), _get("POSTGRES_TEST_USER")
    if not all([host, db, user]):
        raise RuntimeError(
            "No test database configured. Set TEST_DATABASE_URL, or POSTGRES_TEST_HOST, "
            "POSTGRES_TEST_DB, POSTGRES_TEST_USER (and optionally _PASSWORD, _PORT, "
            "_SSLMODE) in the environment or backend/.env."
        )
    sslmode = _get("POSTGRES_TEST_SSLMODE")
    return URL.create(
        "postgresql",
        username=user,
        password=_get("POSTGRES_TEST_PASSWORD"),
        host=host,
        port=int(_get("POSTGRES_TEST_PORT") or 5432),
        database=db,
        query={"sslmode": sslmode} if sslmode else {},
    ).render_as_string(hide_password=False)


TEST_DATABASE_URL = _resolve_test_database_url()


# ai: claude-opus-5-5 | 2026-11-11
# The session fixture drops the whole `public` schema and teardown deletes every
# row, so refuse to run against anything that isn't clearly a throwaway test DB.
_test_db_name = make_url(TEST_DATABASE_URL).database or ""
if not _test_db_name.lower().endswith("_test"):
    raise RuntimeError(
        f"Refusing to run tests against database '{_test_db_name}': "
        "TEST_DATABASE_URL must name a database ending in '_test'."
    )

# ai: claude-sonnet-5-6 | 2026-12-28
# Force test values (not setdefault) before any app module is imported. Process env vars
# take precedence over pydantic-settings' env_file, so the real credentials and the dev
# database never reach the test process.
os.environ.update({
    "DATABASE_URL": TEST_DATABASE_URL,
    "ANTHROPIC_API_KEY": "test-key",
    "MINIO_ENDPOINT": "http://localhost:9000",
    "MINIO_ACCESS_KEY": "test-access-key",
    "MINIO_SECRET_KEY": "test-secret",
    "MINIO_BUCKET_NAME": "test-bucket",
    "SECRET_KEY": "test-secret-key",
    "CORS_ORIGINS": "http://localhost:5173",
})

from app.config import settings  # noqa: E402
from app.database import Base, Tenant  # noqa: E402
from app import models  # noqa: E402, F401 -- registers every table on Base.metadata

_TestSession = sessionmaker(autocommit=False, autoflush=False)


# ai: claude-opus-5-5 | 2026-11-11
def alembic_config() -> Config:
    """Alembic config built in code (no ini file) so env.py skips fileConfig(),
    which would otherwise reconfigure logging and disable the app's loggers."""
    cfg = Config()
    cfg.set_main_option("script_location", str(BACKEND_DIR / "alembic"))
    return cfg


# ai: claude-opus-5-5 | 2026-11-11
@pytest.fixture(scope="session")
def engine():
    """Build the schema from the real Alembic migrations, not create_all, so the
    tests catch drift between the models and the migration chain.

    The schema is reset at the start of the session rather than torn down at the
    end, so an interrupted run never leaves the next one with a stale schema.
    alembic/env.py reads settings.database_url, which is the test DB (forced above).
    """
    db_engine = create_engine(TEST_DATABASE_URL)
    with db_engine.begin() as conn:
        conn.execute(text("DROP SCHEMA public CASCADE"))
        conn.execute(text("CREATE SCHEMA public"))
    command.upgrade(alembic_config(), "head")
    yield db_engine
    db_engine.dispose()


# ai: claude-sonnet-5-6 | 2026-12-28
@pytest.fixture()
def db_session(engine):
    """Per-test session with the default household present; isolation is by deleting
    all rows afterwards."""
    session = _TestSession(bind=engine)
    # Migration 007 creates the default household, but per-test cleanup deletes
    # every row, so get-or-create it each time.
    tenant = session.scalar(select(Tenant).where(Tenant.slug == settings.default_tenant_slug))
    if tenant is None:
        session.add(Tenant(name="Test household", slug=settings.default_tenant_slug))
        session.commit()
    yield session
    session.close()
    with engine.begin() as conn:
        for table in reversed(Base.metadata.sorted_tables):
            conn.execute(table.delete())
