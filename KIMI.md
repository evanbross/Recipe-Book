# Kimi Session Guardrails — Recipe Box

Read this at the start of every session before touching code.

## Known Failure Modes (from prior reviews)

Do not repeat these.

### Rust API
1. **Never return internal error text to the client.** Log it; answer with a stable message.
2. **Never use SELECT-then-INSERT for upserts.** Use `ON CONFLICT`.
3. **Every query on a household-owned table takes a `TenantId` and filters on it.**
4. **Every new `.rs` file needs the copyright/license header.**

### React / Frontend
8. **Delete unused CSS module classes.** After removing JSX references, grep the `.module.css` file and delete orphaned classes.

---

## Pre-Submit Checks (run these before saying "done")

Paste the output of each command in your final response.

### Backend
```bash
cd backend-rust
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

# after a migration change, with TEST_DATABASE_URL and TEST_MINIO_* set (see the README)
cargo test --locked -- --include-ignored --skip the_real_api_accepts
```

### Frontend
```bash
cd frontend

# 1. Build must pass
npm run build || echo "BUILD_FAILED"

# 2. Unused CSS module classes
# List all classes referenced in JSX
# grep -roh 'styles\.[A-Za-z0-9_]*' src/pages/*.jsx src/components/*.jsx | sed 's/styles\.//' | sort -u > /tmp/used.txt
# List all classes defined in CSS
# grep -o '^\.[A-Za-z0-9_-]*' src/pages/*.module.css src/components/*.module.css | sed 's/^\.//' | sort -u > /tmp/defined.txt
# Diff them
# comm -23 /tmp/defined.txt /tmp/used.txt
```

---

## Done Criteria

Before declaring a task complete, confirm:

- [ ] I ran the backend checks above and they are clean (or I explained why a hit is acceptable).
- [ ] I ran `npm run build` in `frontend/` and it succeeded.
- [ ] I grepped for unused CSS module classes and removed any orphans.
- [ ] Any new source file has the full copyright header.
- [ ] No internal error text is returned to API callers.
