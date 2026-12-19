# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
"""Name who a recipe came from: recipes.source_originator.

The card on the dashboard shows where a recipe came from (email, web, photo) and by whom
("Serious Eats"). The type and URL are already stored; the originator of an email was not
stored anywhere, so it is kept on the recipe itself.
"""
from __future__ import annotations

import sqlalchemy as sa
from alembic import op

revision = "011"
down_revision = "010"
branch_labels = None
depends_on = None

# A web recipe already has a tag in the household's "Source" category naming its site
# ("Milk Street"); that name is the originator the card should show. Emails and photos have
# no such record, so they stay empty and the card falls back to the source type.
_BACKFILL_FROM_SOURCE_TAG = """
UPDATE recipes SET source_originator = named.name
FROM (
    SELECT DISTINCT ON (recipe_tags.recipe_id) recipe_tags.recipe_id, tags.name
    FROM recipe_tags
    JOIN tags ON tags.id = recipe_tags.tag_id
    JOIN tag_categories ON tag_categories.id = tags.category_id
    WHERE tag_categories.slug = 'source'
    ORDER BY recipe_tags.recipe_id, tags.id
) AS named
WHERE recipes.id = named.recipe_id AND recipes.source_type = 'web'
"""


# ai: claude-sonnet-5-5 | 2026-12-19
def upgrade() -> None:
    op.add_column("recipes", sa.Column("source_originator", sa.Text(), nullable=True))
    op.execute(_BACKFILL_FROM_SOURCE_TAG)


# ai: claude-sonnet-5-5 | 2026-12-19
def downgrade() -> None:
    op.drop_column("recipes", "source_originator")
