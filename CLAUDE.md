@../Dev-Standards/COMMON_CODING_STANDARDS.md
@../Dev-Standards/RUST_STANDARDS.md
@../Dev-Standards/DATABASE_STANDARDS.md
@../Dev-Standards/JAVASCRIPT_TYPESCRIPT_STANDARDS.md
@../Dev-Standards/REACT_STANDARDS.md
@../Dev-Standards/TESTING_STANDARDS.md
@../Dev-Standards/INFRASTRUCTURE_STANDARDS.md
@../Dev-Standards/GOOGLE_CODING_STANDARDS.md

## Where the code lives

The API is `backend-rust/` (Axum) and the frontend `frontend/` (React). There is no Python left: the FastAPI app was
retired on 2026-12-28 (last commit with it: `6400337`), and Alembic, the ORM models and the Python tools
followed (last commit with them: `6e6f8a3`). The schema is owned by `backend-rust/migrations/`: a schema change
is a new migration file there, and an applied one is never edited. `recipe-api migrate` runs them; API startup
does not. See `AGENTS.md` and the README. The self-hosted deployment is `deploy/`; see `deploy/README.md`.
