@../Dev-Standards/COMMON_CODING_STANDARDS.md
@../Dev-Standards/PYTHON_STANDARDS.md
@../Dev-Standards/RUST_STANDARDS.md
@../Dev-Standards/DATABASE_STANDARDS.md
@../Dev-Standards/JAVASCRIPT_TYPESCRIPT_STANDARDS.md
@../Dev-Standards/REACT_STANDARDS.md
@../Dev-Standards/TESTING_STANDARDS.md
@../Dev-Standards/INFRASTRUCTURE_STANDARDS.md
@../Dev-Standards/GOOGLE_CODING_STANDARDS.md

## Where the code lives

The API is `backend-rust/` (Axum), the only one; the FastAPI app was retired on 2026-12-28 (its last commit is
`6400337`). `backend/` holds what stays in Python: the Alembic migrations and ORM models that own the schema,
the settings `main.py` reads from `backend/.env`, and the image backup script. A schema change is a model change
plus a migration there. See `AGENTS.md` and the README's "Rust API" section. The self-hosted deployment is
`deploy/`; see `deploy/README.md`.

## SQLAlchemy / Python Datetime

Never use `datetime.utcnow` as a column default — it is deprecated in Python 3.12+. Always use `lambda: datetime.now(timezone.utc)` instead:

```python
# Wrong
created_at = Column(DateTime, default=datetime.utcnow)

# Right
created_at = Column(DateTime, default=lambda: datetime.now(timezone.utc))
```

## Pydantic Settings

Always use `SettingsConfigDict` instead of the inner `class Config` pattern, which is deprecated in Pydantic v2:

```python
# Wrong
class Settings(BaseSettings):
    class Config:
        env_file = ".env"

# Right
class Settings(BaseSettings):
    model_config = SettingsConfigDict(env_file=".env")
```
