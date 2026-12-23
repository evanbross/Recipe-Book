# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
"""Let a web page wait in the review queue: a candidate need not come from an email.

scanned_email_id becomes optional, and web_source_url / web_image_url / web_site_name hold the page
address, its picture and the site's name for a candidate made from a page (all NULL for one made
from an email).
"""
from __future__ import annotations

import sqlalchemy as sa
from alembic import op

revision = "013"
down_revision = "012"
branch_labels = None
depends_on = None


# ai: claude-sonnet-5-5 | 2026-12-23
def upgrade() -> None:
    op.alter_column("email_recipe_candidates", "scanned_email_id", existing_type=sa.Integer(), nullable=True)
    op.add_column("email_recipe_candidates", sa.Column("web_source_url", sa.Text(), nullable=True))
    op.add_column("email_recipe_candidates", sa.Column("web_image_url", sa.Text(), nullable=True))
    op.add_column("email_recipe_candidates", sa.Column("web_site_name", sa.Text(), nullable=True))


# ai: claude-sonnet-5-5 | 2026-12-23
def downgrade() -> None:
    # A page candidate has no email to point at, so it cannot survive the NOT NULL column.
    op.execute("DELETE FROM email_recipe_candidates WHERE scanned_email_id IS NULL")
    op.drop_column("email_recipe_candidates", "web_site_name")
    op.drop_column("email_recipe_candidates", "web_image_url")
    op.drop_column("email_recipe_candidates", "web_source_url")
    op.alter_column("email_recipe_candidates", "scanned_email_id", existing_type=sa.Integer(), nullable=False)
