/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-30
//! `recipe-api migrate`: brings the database to the latest schema (`migrations/`), taking over
//! one that Alembic built without running the baseline again.

use std::fmt;

use sqlx::PgPool;
use sqlx::migrate::{MigrateError, Migrator};

static MIGRATOR: Migrator = sqlx::migrate!();

/// The one Alembic revision whose schema the baseline reproduces.
const ADOPTABLE_REVISION: &str = "016";
const BASELINE_VERSION: i64 = 1;

#[derive(Debug)]
pub enum Error {
    /// Alembic built this database, but not to the revision the baseline starts from.
    UnadoptableRevision(Vec<String>),
    Database(sqlx::Error),
    Migration(MigrateError),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnadoptableRevision(found) => write!(
                formatter,
                "this database is at Alembic revision {found:?}, not {ADOPTABLE_REVISION}. Upgrade it with \
                 Alembic (commit 1a643b2) first; nothing was changed"
            ),
            Self::Database(error) => write!(formatter, "could not read the database: {error}"),
            Self::Migration(error) => write!(formatter, "migration failed: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnadoptableRevision(_) => None,
            Self::Database(error) => Some(error),
            Self::Migration(error) => Some(error),
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl From<MigrateError> for Error {
    fn from(error: MigrateError) -> Self {
        Self::Migration(error)
    }
}

async fn table_exists(pool: &PgPool, name: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass('public.' || $1) IS NOT NULL").bind(name).fetch_one(pool).await
}

/// True if Alembic built this database and `sqlx` has not recorded anything in it yet.
async fn needs_adoption(pool: &PgPool) -> Result<bool, Error> {
    if !table_exists(pool, "alembic_version").await? {
        return Ok(false);
    }
    if table_exists(pool, "_sqlx_migrations").await? {
        let recorded: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations)").fetch_one(pool).await?;
        if recorded {
            return Ok(false);
        }
    }
    let revisions: Vec<String> = sqlx::query_scalar("SELECT version_num::text FROM alembic_version").fetch_all(pool).await?;
    if revisions != [ADOPTABLE_REVISION] {
        return Err(Error::UnadoptableRevision(revisions));
    }
    Ok(true)
}

/// Runs whatever is pending. Safe to run again, and from two machines at once (`sqlx` holds
/// an advisory lock, which needs a direct connection rather than a transaction pooler).
///
/// # Errors
/// A database at another Alembic revision is left untouched; otherwise a failed query or
/// migration.
pub async fn run(pool: &PgPool) -> Result<(), Error> {
    if needs_adoption(pool).await? {
        MIGRATOR.skip(pool, Some(BASELINE_VERSION)).await?;
        tracing::info!("adopted the Alembic schema at revision {ADOPTABLE_REVISION}");
    }
    MIGRATOR.run(pool).await?;
    tracing::info!("the database schema is up to date");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDatabase;

    /// The schema as Alembic left it: the baseline's SQL run by hand, plus its version table.
    async fn built_by_alembic(database: &TestDatabase, revision: &str) {
        let baseline = MIGRATOR.iter().next().expect("there is a baseline");
        sqlx::raw_sql(baseline.sql.clone()).execute(&database.pool).await.expect("the baseline applies");
        sqlx::raw_sql("CREATE TABLE alembic_version (version_num varchar(32) NOT NULL)")
            .execute(&database.pool)
            .await
            .expect("version table");
        sqlx::query("INSERT INTO alembic_version VALUES ($1)").bind(revision).execute(&database.pool).await.expect("revision");
    }

    async fn recorded(pool: &PgPool) -> Vec<i64> {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await.expect("recorded")
    }

    async fn households(pool: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT slug::text FROM tenants ORDER BY id").fetch_all(pool).await.expect("households")
    }

    fn every_version() -> Vec<i64> {
        MIGRATOR.iter().map(|migration| migration.version).collect()
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres)"]
    async fn builds_an_empty_database_and_does_nothing_the_second_time() {
        let database = TestDatabase::empty().await;

        run(&database.pool).await.expect("first run");
        run(&database.pool).await.expect("second run");

        assert_eq!(recorded(&database.pool).await, every_version());
        assert_eq!(households(&database.pool).await, ["default"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres)"]
    async fn adopts_an_alembic_database_without_touching_its_rows() {
        let database = TestDatabase::empty().await;
        built_by_alembic(&database, ADOPTABLE_REVISION).await;
        database.household("ours").await;

        run(&database.pool).await.expect("adoption");
        run(&database.pool).await.expect("a later run");

        assert_eq!(recorded(&database.pool).await, every_version());
        assert_eq!(households(&database.pool).await, ["default", "ours"], "the baseline was not run again");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres)"]
    async fn refuses_another_alembic_revision_and_changes_nothing() {
        let database = TestDatabase::empty().await;
        built_by_alembic(&database, "015").await;

        let error = run(&database.pool).await.expect_err("015 is not adoptable");

        assert!(matches!(error, Error::UnadoptableRevision(found) if found == ["015"]));
        assert!(!table_exists(&database.pool, "_sqlx_migrations").await.expect("lookup"));
    }
}
