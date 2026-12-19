# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
# ai: claude-sonnet-5-5 | 2026-12-19
"""Migration 011 against recipes that already exist, in both directions.

Steps the shared test DB down to 010 and back. Every test leaves it at head, so the
rest of the suite is unaffected; row cleanup is db_session's job.
"""
from collections.abc import Iterator

import pytest
from alembic import command
from sqlalchemy import Engine, inspect, text
from sqlalchemy.engine import Connection
from sqlalchemy.orm import Session

from tests.conftest import alembic_config


@pytest.fixture()
def at_010(engine: Engine, db_session: Session) -> Iterator[Engine]:
    # End db_session's open transaction first: its household lookup holds a lock
    # that would block the downgrade's ALTER TABLE forever.
    db_session.rollback()
    command.downgrade(alembic_config(), "010")
    try:
        yield engine
    finally:
        command.upgrade(alembic_config(), "head")


def _seed(conn: Connection) -> dict[str, int]:
    tenant_id = conn.execute(text("SELECT id FROM tenants WHERE slug = 'default'")).scalar_one()
    category_id = conn.execute(text(
        "INSERT INTO tag_categories (tenant_id, name, slug) VALUES (:t, 'Source', 'source') RETURNING id"
    ), {"t": tenant_id}).scalar_one()
    other_category_id = conn.execute(text(
        "INSERT INTO tag_categories (tenant_id, name, slug) VALUES (:t, 'Cuisine', 'cuisine') RETURNING id"
    ), {"t": tenant_id}).scalar_one()
    source_tag = conn.execute(text(
        "INSERT INTO tags (tenant_id, name, slug, category_id) VALUES (:t, 'Milk Street', 'milk-street', :c) RETURNING id"
    ), {"t": tenant_id, "c": category_id}).scalar_one()
    cuisine_tag = conn.execute(text(
        "INSERT INTO tags (tenant_id, name, slug, category_id) VALUES (:t, 'Italian', 'italian', :c) RETURNING id"
    ), {"t": tenant_id, "c": other_category_id}).scalar_one()

    def recipe(title: str, source_type: str) -> int:
        return conn.execute(text(
            "INSERT INTO recipes (tenant_id, title, source_type, image_pending, created_at, updated_at) "
            "VALUES (:t, :title, :type, false, now(), now()) RETURNING id"
        ), {"t": tenant_id, "title": title, "type": source_type}).scalar_one()

    ids = {
        "web": recipe("From the web", "web"),
        "web_untagged": recipe("Web without a source tag", "web"),
        "email": recipe("From an email", "email"),
        "email_tagged": recipe("An email whose page was tagged", "email"),
    }
    for key, tag in (("web", source_tag), ("web", cuisine_tag), ("email_tagged", source_tag)):
        conn.execute(text("INSERT INTO recipe_tags (recipe_id, tag_id) VALUES (:r, :t)"), {"r": ids[key], "t": tag})
    return ids


def test_upgrade_names_a_web_recipe_by_its_source_tag_and_leaves_the_rest_empty(at_010: Engine) -> None:
    with at_010.begin() as conn:
        ids = _seed(conn)

    command.upgrade(alembic_config(), "011")

    with at_010.connect() as conn:
        found = dict(conn.execute(text("SELECT id, source_originator FROM recipes")).all())
    assert found[ids["web"]] == "Milk Street", "the Source tag names it; its Cuisine tag is not the originator"
    assert found[ids["web_untagged"]] is None
    assert found[ids["email"]] is None, "an email's sender was never stored, so there is nothing to backfill"
    assert found[ids["email_tagged"]] is None, "only web recipes are named by their source tag"


def test_downgrade_then_upgrade_round_trips(at_010: Engine) -> None:
    command.upgrade(alembic_config(), "011")
    assert "source_originator" in {column["name"] for column in inspect(at_010).get_columns("recipes")}

    command.downgrade(alembic_config(), "010")
    assert "source_originator" not in {column["name"] for column in inspect(at_010).get_columns("recipes")}

    command.upgrade(alembic_config(), "011")
    assert "source_originator" in {column["name"] for column in inspect(at_010).get_columns("recipes")}
