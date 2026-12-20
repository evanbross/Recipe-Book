# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
# ai: claude-sonnet-5-5 | 2026-12-19
"""The dev-only .env template step in app.config, and the opt-out the container images use."""
from pathlib import Path

import pytest

from app.config import _ENV_TEMPLATE, _ensure_env_file


def test_a_missing_env_file_is_created_from_the_template_and_stops_startup(tmp_path: Path) -> None:
    env_file = tmp_path / ".env"

    with pytest.raises(SystemExit) as stopped:
        _ensure_env_file(env_file, {})

    assert stopped.value.code == 1
    assert env_file.read_text(encoding="utf-8") == _ENV_TEMPLATE


def test_an_existing_env_file_is_left_alone(tmp_path: Path) -> None:
    env_file = tmp_path / ".env"
    env_file.write_text("SECRET_KEY=mine\n", encoding="utf-8")

    _ensure_env_file(env_file, {})

    assert env_file.read_text(encoding="utf-8") == "SECRET_KEY=mine\n"


def test_settings_from_env_skips_the_template_and_writes_nothing(tmp_path: Path) -> None:
    env_file = tmp_path / ".env"

    _ensure_env_file(env_file, {"SETTINGS_FROM_ENV": "1"})

    assert not env_file.exists()


@pytest.mark.parametrize("value", ["", "0", "true", "yes"])
def test_only_the_explicit_opt_out_counts(tmp_path: Path, value: str) -> None:
    env_file = tmp_path / ".env"

    with pytest.raises(SystemExit):
        _ensure_env_file(env_file, {"SETTINGS_FROM_ENV": value})

    assert env_file.exists()
