# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
"""Let a household keep its own notes on a recipe: recipes.notes."""
from __future__ import annotations

import sqlalchemy as sa
from alembic import op

revision = "012"
down_revision = "011"
branch_labels = None
depends_on = None


# ai: claude-sonnet-5-5 | 2026-12-19
def upgrade() -> None:
    op.add_column("recipes", sa.Column("notes", sa.Text(), nullable=True))


# ai: claude-sonnet-5-5 | 2026-12-19
def downgrade() -> None:
    op.drop_column("recipes", "notes")
