# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
"""Source aliases: other names a household counts as one recipe source."""
from __future__ import annotations

import sqlalchemy as sa
from alembic import op

revision = "015"
down_revision = "014"
branch_labels = None
depends_on = None


# ai: claude-sonnet-5-6 | 2026-12-28
def upgrade() -> None:
    op.create_table(
        "source_aliases",
        sa.Column("sal_id", sa.Integer(), primary_key=True),
        sa.Column("tenant_id", sa.Integer(), sa.ForeignKey("tenants.id", ondelete="CASCADE"), nullable=False),
        sa.Column("sal_alias", sa.String(100), nullable=False),
        # The slug of sal_alias, so matching ignores case, accents and punctuation.
        sa.Column("sal_alias_key", sa.Text(), nullable=False),
        sa.Column("sal_source", sa.String(100), nullable=False),
        sa.UniqueConstraint("tenant_id", "sal_alias_key", name="uq_source_aliases_tenant_id_alias_key"),
    )


# ai: claude-sonnet-5-6 | 2026-12-28
def downgrade() -> None:
    op.drop_table("source_aliases")
