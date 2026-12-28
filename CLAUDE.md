@../Dev-Standards/COMMON_CODING_STANDARDS.md
@../Dev-Standards/PYTHON_STANDARDS.md
@../Dev-Standards/RUST_STANDARDS.md
@../Dev-Standards/DATABASE_STANDARDS.md
@../Dev-Standards/JAVASCRIPT_TYPESCRIPT_STANDARDS.md
@../Dev-Standards/REACT_STANDARDS.md
@../Dev-Standards/FASTAPI_STANDARDS.md
@../Dev-Standards/TESTING_STANDARDS.md
@../Dev-Standards/INFRASTRUCTURE_STANDARDS.md

## backend-rust

A Rust (Axum) API at `backend-rust/` (`/health`, tags (list/create categories, list/create/delete tags), the watch list (6), the household (view, invites, remove member), recipes (list/get/create/patch/delete), `/search`, image serving, the image picker (candidates, skip, select-image), tag suggestions, recipe capture (url, html, scan, image), sign-in (Google, password, passkeys), admin/SMTP, the recipe purge and the email scan: every route is ported; site import `/crawl` exists only here). It registers its own Caddy route (same id as the
FastAPI backend, so run one at a time). `main.py` starts it only with `RECIPE_BACKEND=rust`
(default `python`). The self-hosted deployment (Docker Compose, the Rust API only) is `deploy/`; see `deploy/README.md`. See `AGENTS.md` and the README's "Rust backend" section.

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
