# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
"""Several photos per recipe, and source notes and photos for recipes waiting for review."""
from __future__ import annotations

import sqlalchemy as sa
from alembic import op
from sqlalchemy.dialects import postgresql

revision = "016"
down_revision = "015"
branch_labels = None
depends_on = None


# ai: claude-sonnet-5-6 | 2026-12-29
def upgrade() -> None:
    op.create_table(
        "recipe_photos",
        sa.Column("pho_id", sa.Integer(), primary_key=True),
        sa.Column("tenant_id", sa.Integer(), sa.ForeignKey("tenants.id", ondelete="CASCADE"), nullable=False),
        sa.Column("pho_recipe_id", sa.Integer(), sa.ForeignKey("recipes.id", ondelete="CASCADE"), nullable=False),
        sa.Column("pho_image_key", sa.Text(), nullable=False),
        sa.Column("pho_thumbnail_key", sa.Text()),
        # Where it was downloaded from, so the same picture isn't stored twice.
        sa.Column("pho_source_url", sa.Text()),
        # The instruction step it shows, counted from 1; NULL for a photo of the whole recipe.
        sa.Column("pho_step", sa.Integer()),
    )
    op.create_index("ix_recipe_photos_recipe", "recipe_photos", ["tenant_id", "pho_recipe_id"])
    # Every stored picture is a photo; recipes.image_key only says which one is the main one.
    op.execute(
        "INSERT INTO recipe_photos (tenant_id, pho_recipe_id, pho_image_key, pho_thumbnail_key) "
        "SELECT tenant_id, id, image_key, thumbnail_key FROM recipes WHERE image_key IS NOT NULL AND image_key <> ''"
    )
    op.add_column("email_recipe_candidates", sa.Column("erc_notes", sa.Text()))
    op.add_column(
        "email_recipe_candidates",
        sa.Column("erc_photos", postgresql.JSONB(), nullable=False, server_default=sa.text("'[]'::jsonb")),
    )


# ai: claude-sonnet-5-6 | 2026-12-29
def downgrade() -> None:
    op.drop_column("email_recipe_candidates", "erc_photos")
    op.drop_column("email_recipe_candidates", "erc_notes")
    op.drop_table("recipe_photos")
