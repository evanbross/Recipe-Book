# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
"""Site imports: crawl_sites (one per start address) and crawl_pages, the record of which pages
have been handled and which are still to do, so a later run resumes where the last one stopped.
"""
from __future__ import annotations

import sqlalchemy as sa
from alembic import op

revision = "014"
down_revision = "013"
branch_labels = None
depends_on = None


# ai: claude-sonnet-5-6 | 2026-12-28
def upgrade() -> None:
    op.create_table(
        "crawl_sites",
        sa.Column("crs_id", sa.Integer(), primary_key=True),
        sa.Column("tenant_id", sa.Integer(), sa.ForeignKey("tenants.id", ondelete="CASCADE"), nullable=False),
        sa.Column("crs_start_url", sa.Text(), nullable=False),
        sa.Column("crs_message", sa.Text(), nullable=True),
        sa.Column("crs_last_run_at", sa.DateTime(timezone=True), nullable=True),
        sa.Column("crs_created_at", sa.DateTime(timezone=True), nullable=False, server_default=sa.func.now()),
        sa.UniqueConstraint("tenant_id", "crs_start_url", name="uq_crawl_sites_tenant_id_start_url"),
    )
    op.create_table(
        "crawl_pages",
        sa.Column("crp_id", sa.Integer(), primary_key=True),
        sa.Column("tenant_id", sa.Integer(), sa.ForeignKey("tenants.id", ondelete="CASCADE"), nullable=False),
        sa.Column("crp_site_id", sa.Integer(), sa.ForeignKey("crawl_sites.crs_id", ondelete="CASCADE"), nullable=False),
        sa.Column("crp_url", sa.Text(), nullable=False),
        # "pending" | "queued" | "duplicate" | "skipped" | "failed"
        sa.Column("crp_status", sa.String(20), nullable=False, server_default="pending"),
        # Whether the links on this page are collected too (a listing page, not a recipe).
        sa.Column("crp_follows", sa.Boolean(), nullable=False, server_default=sa.false()),
        sa.Column("crp_depth", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("crp_attempts", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("crp_detail", sa.Text(), nullable=True),
        sa.Column("crp_checked_at", sa.DateTime(timezone=True), nullable=True),
        sa.UniqueConstraint("crp_site_id", "crp_url", name="uq_crawl_pages_site_id_url"),
    )
    op.create_index("ix_crawl_pages_tenant_id_url", "crawl_pages", ["tenant_id", "crp_url"])
    op.create_index("ix_crawl_pages_site_id_status", "crawl_pages", ["crp_site_id", "crp_status"])


# ai: claude-sonnet-5-6 | 2026-12-28
def downgrade() -> None:
    op.drop_table("crawl_pages")
    op.drop_table("crawl_sites")
