# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
# ai: claude-sonnet-5-5 | 2026-12-19
"""Migration 012 (recipes.notes) keeps existing recipes and round-trips.

Steps the shared test DB down to 011 and back. Every test leaves it at head, so the
rest of the suite is unaffected; row cleanup is db_session's job.
"""
from collections.abc import Iterator

import pytest
from alembic import command
from sqlalchemy import Engine, inspect, text
from sqlalchemy.orm import Session

from tests.conftest import alembic_config


@pytest.fixture()
def at_011(engine: Engine, db_session: Session) -> Iterator[Engine]:
    # End db_session's open transaction first: its household lookup holds a lock
    # that would block the downgrade's ALTER TABLE forever.
    db_session.rollback()
    command.downgrade(alembic_config(), "011")
    try:
        yield engine
    finally:
        command.upgrade(alembic_config(), "head")


def _columns(engine: Engine) -> set[str]:
    return {column["name"] for column in inspect(engine).get_columns("recipes")}


def test_upgrade_keeps_existing_recipes_with_no_notes(at_011: Engine) -> None:
    with at_011.begin() as conn:
        tenant_id = conn.execute(text("SELECT id FROM tenants WHERE slug = 'default'")).scalar_one()
        conn.execute(text(
            "INSERT INTO recipes (tenant_id, title, source_type, image_pending, created_at, updated_at) "
            "VALUES (:t, 'Old recipe', 'manual', false, now(), now())"
        ), {"t": tenant_id})

    command.upgrade(alembic_config(), "012")

    with at_011.connect() as conn:
        notes = conn.execute(text("SELECT notes FROM recipes WHERE title = 'Old recipe'")).scalar_one()
    assert notes is None


def test_downgrade_then_upgrade_round_trips(at_011: Engine) -> None:
    command.upgrade(alembic_config(), "012")
    assert "notes" in _columns(at_011)

    command.downgrade(alembic_config(), "011")
    assert "notes" not in _columns(at_011)

    command.upgrade(alembic_config(), "012")
    assert "notes" in _columns(at_011)
