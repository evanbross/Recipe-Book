# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
# ai: claude-sonnet-5-5 | 2026-12-17
"""The dev entry point (repo-root main.py): the Caddy route it owns.

main.py starts processes and talks to Caddy, so only its pure decisions are unit tested
here; the route-matching claim is checked against the real dev Caddy, which is skipped
when Caddy isn't running.
"""
from __future__ import annotations

import importlib
import sys
import threading
import urllib.error
import urllib.request
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from types import ModuleType

import pytest
from zt_common import caddy_registry

from app.config import GOOGLE_CREDENTIALS_FILE, GOOGLE_TOKEN_FILE

_REPO_ROOT = Path(__file__).resolve().parents[2]
_API = ["/api", "/api/*"]


@pytest.fixture
def dev_main(monkeypatch: pytest.MonkeyPatch) -> Iterator[ModuleType]:
    # main.py lives at the repo root, outside the backend package path.
    monkeypatch.syspath_prepend(str(_REPO_ROOT))
    sys.modules.pop("main", None)
    module = importlib.import_module("main")
    yield module
    sys.modules.pop("main", None)


# ai: claude-sonnet-5-6 | 2026-12-28
def test_main_py_registers_only_the_frontend_route(dev_main: ModuleType) -> None:
    routes = dev_main._caddy_routes(5174)

    assert [route["@id"] for route in routes] == [dev_main._CADDY_ROUTE_IDS[1]]
    assert routes[0]["handle"][0]["upstreams"][0]["dial"] == "host.docker.internal:5174"  # type: ignore[index]


def test_frontend_route_excludes_api_so_registration_order_cannot_matter(dev_main: ModuleType) -> None:
    frontend = dev_main._caddy_routes(5174)[0]

    assert frontend["match"][0]["not"] == [{"path": _API}]  # type: ignore[index]


class _Identify(BaseHTTPRequestHandler):
    """Answers with '<label>:<path it received>' so a test can see which route served it."""

    label = ""

    def do_GET(self) -> None:  # noqa: N802 -- BaseHTTPRequestHandler's required name
        body = f"{self.label}:{self.path}".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args: object) -> None:
        pass


def _serve(label: str) -> HTTPServer:
    # 0.0.0.0, not loopback: Caddy runs in Docker and reaches us via host.docker.internal.
    handler = type(f"Identify_{label}", (_Identify,), {"label": label})
    server = HTTPServer(("0.0.0.0", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def _get_through_caddy(host: str, path: str) -> str:
    request = urllib.request.Request(f"http://127.0.0.1{path}", headers={"Host": host})
    with urllib.request.urlopen(request, timeout=5) as response:
        return response.read().decode()


def test_api_requests_reach_the_api_even_if_the_frontend_route_was_added_first(
    dev_main: ModuleType, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Contract with the real Caddy: two processes register routes, so after
    a Caddy restart the catch-all frontend route can end up ahead of the API route. It
    must not swallow /api. A throwaway hostname keeps this off the real recipe-box routes."""
    name = "recipe-box-entry-test"
    monkeypatch.setattr(dev_main, "_CADDY_APP_NAME", name)
    monkeypatch.setattr(dev_main, "_CADDY_ROUTE_IDS", (f"app-{name}-api", f"app-{name}-frontend"))
    monkeypatch.setattr(caddy_registry, "_resolved_admin_url", None)
    admin = caddy_registry.resolve_admin_url()
    try:
        urllib.request.urlopen(
            urllib.request.Request(f"{admin}/config/", headers={"Origin": admin}), timeout=2
        ).close()
    except OSError:
        pytest.skip("the shared dev Caddy is not running (cd ../infra && docker-compose up -d)")

    api_server, frontend_server = _serve("api"), _serve("frontend")
    frontend_route = dev_main._caddy_routes(frontend_server.server_address[1])[0]
    # The shape backend-rust/src/caddy.rs registers.
    api_route = {
        "@id": dev_main._CADDY_ROUTE_IDS[0],
        "match": [{"host": [f"{name}.localhost"], "path": _API}],
        "handle": [
            {"handler": "rewrite", "strip_path_prefix": "/api"},
            {"handler": "reverse_proxy", "upstreams": [{"dial": f"host.docker.internal:{api_server.server_address[1]}"}]},
        ],
    }
    try:
        # The bad order on purpose: frontend first, then API.
        assert caddy_registry.register_route(frontend_route, admin_url=admin)
        assert caddy_registry.register_route(api_route, admin_url=admin)
        host = f"{name}.localhost"

        assert _get_through_caddy(host, "/api/recipes") == "api:/recipes"  # prefix stripped
        assert _get_through_caddy(host, "/api") == "api:/"
        assert _get_through_caddy(host, "/recipes/1") == "frontend:/recipes/1"
    finally:
        for route_id in dev_main._CADDY_ROUTE_IDS:
            caddy_registry.delete_route(route_id, admin_url=admin)
        api_server.shutdown()
        frontend_server.shutdown()


# ai: claude-sonnet-5-5 | 2026-12-17
def test_rust_settings_come_from_the_python_settings(
    dev_main: ModuleType, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Crosses the real boundary: main.py asks a subprocess that imports app.config."""
    monkeypatch.setenv("DATABASE_URL", "postgresql://user:pw@db.example/recipes_test")
    monkeypatch.setenv("APP_PUBLIC_URL", "http://example.localhost/")
    monkeypatch.setenv("CORS_ORIGINS", "http://a.localhost:5173,http://b.localhost")
    monkeypatch.setenv("MINIO_ENDPOINT", "http://minio.example:9000")
    monkeypatch.setenv("MINIO_ACCESS_KEY", "access")
    monkeypatch.setenv("MINIO_SECRET_KEY", "secret")
    monkeypatch.setenv("MINIO_BUCKET_NAME", "bucket")
    monkeypatch.setenv("ANTHROPIC_API_KEY", "sk-ant-test")
    monkeypatch.setenv("CLAUDE_MODEL", "claude-test-model")
    monkeypatch.setenv("SECRET_KEY", "a-test-secret-key")
    monkeypatch.setenv("SESSION_LIFETIME_DAYS", "14")
    monkeypatch.setenv("REAUTH_WINDOW_MINUTES", "7")
    monkeypatch.setenv("AUTH_ALLOWED_EMAILS", "Cook@Example.com, other@example.com")
    monkeypatch.setenv("AUTH_ADMIN_EMAILS", "admin@example.com")
    monkeypatch.setenv("SMTP_HOST", "smtp.example")
    monkeypatch.setenv("SMTP_PORT", "2525")
    monkeypatch.setenv("SMTP_USER", "mailer")
    monkeypatch.setenv("SMTP_PASSWORD", "mail-secret")
    monkeypatch.setenv("SMTP_USE_TLS", "true")
    monkeypatch.setenv("SMTP_FROM_ADDRESS", "from@example.com")
    monkeypatch.setenv("EMAIL_SCAN_LABELS", "Cooking,Dinner")
    monkeypatch.setenv("EMAIL_SCAN_INBOX_LOOKBACK_DAYS", "12")
    monkeypatch.setenv("EMAIL_SCAN_MAX_PER_FOLDER", "0")

    settings = dev_main._rust_settings()

    assert settings == {
        "DATABASE_URL": "postgresql://user:pw@db.example/recipes_test",
        "APP_PUBLIC_URL": "http://example.localhost",
        "CORS_ORIGINS": "http://a.localhost:5173,http://b.localhost",
        "API_PUBLIC_PREFIX": "/api",
        "MINIO_ENDPOINT": "http://minio.example:9000",
        "MINIO_ACCESS_KEY": "access",
        "MINIO_SECRET_KEY": "secret",
        "MINIO_BUCKET_NAME": "bucket",
        "ANTHROPIC_API_KEY": "sk-ant-test",
        "CLAUDE_MODEL": "claude-test-model",
        # Sign-in and mail (backend-rust/src/config.rs reads each of these). The lists go through
        # as typed: the Rust side trims and lower-cases them itself.
        "SECRET_KEY": "a-test-secret-key",
        "SESSION_LIFETIME_DAYS": "14",
        "REAUTH_WINDOW_MINUTES": "7",
        "AUTH_ALLOWED_EMAILS": "Cook@Example.com, other@example.com",
        "AUTH_ADMIN_EMAILS": "admin@example.com",
        "DEFAULT_TENANT_SLUG": "default",
        "GOOGLE_CREDENTIALS_FILE": str(GOOGLE_CREDENTIALS_FILE),
        "SMTP_HOST": "smtp.example",
        "SMTP_PORT": "2525",
        "SMTP_USER": "mailer",
        "SMTP_PASSWORD": "mail-secret",
        "SMTP_USE_TLS": "True",
        "SMTP_FROM_ADDRESS": "from@example.com",
        # The email scan's defaults and the Gmail token file.
        "GOOGLE_TOKEN_FILE": str(GOOGLE_TOKEN_FILE),
        "EMAIL_SCAN_LABELS": "Cooking,Dinner",
        "EMAIL_SCAN_INBOX_LOOKBACK_DAYS": "12",
        "EMAIL_SCAN_MAX_PER_FOLDER": "0",
    }
