# =============================================================================
# Copyright (c) 2026 ZombieTech LLC. All rights reserved.
#
# SPDX-License-Identifier: PolyForm-Strict-1.0.0
# See LICENSE in the project root for the full terms.
#
# Licensing inquiries: license@zombietech.biz
# =============================================================================
# ai: claude-sonnet-5-5 | 2026-12-17
"""The dev entry point (repo-root main.py): which Caddy routes it owns per backend.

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


def _ids(routes: list[dict[str, object]]) -> list[object]:
    return [route["@id"] for route in routes]


def test_python_backend_registers_api_then_frontend(dev_main: ModuleType) -> None:
    routes = dev_main._caddy_routes(8123, 5174)

    assert _ids(routes) == list(dev_main._CADDY_ROUTE_IDS)
    api = routes[0]
    assert api["handle"][0] == {"handler": "rewrite", "strip_path_prefix": "/api"}  # type: ignore[index]  # noqa: E501
    assert api["handle"][1]["upstreams"][0]["dial"] == "host.docker.internal:8123"  # type: ignore[index]
    assert routes[1]["handle"][0]["upstreams"][0]["dial"] == "host.docker.internal:5174"  # type: ignore[index]


def test_rust_backend_leaves_the_api_route_to_the_rust_process(dev_main: ModuleType) -> None:
    routes = dev_main._caddy_routes(None, 5174)

    assert _ids(routes) == [dev_main._CADDY_ROUTE_IDS[1]]


def test_frontend_route_excludes_api_so_registration_order_cannot_matter(dev_main: ModuleType) -> None:
    frontend = dev_main._caddy_routes(None, 5174)[0]

    assert frontend["match"][0]["not"] == [{"path": _API}]  # type: ignore[index]


@pytest.mark.parametrize(
    ("backend", "expected_ids"),
    [("python", [0, 1]), ("rust", [1])],
)
def test_reconciler_watches_only_routes_main_py_registers(
    dev_main: ModuleType, monkeypatch: pytest.MonkeyPatch, backend: str, expected_ids: list[int]
) -> None:
    monkeypatch.setattr(dev_main, "_BACKEND", backend)

    assert dev_main._owned_route_ids() == [dev_main._CADDY_ROUTE_IDS[i] for i in expected_ids]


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
    """Contract with the real Caddy: with RECIPE_BACKEND=rust two processes register routes, so
    after a Caddy restart the catch-all frontend route can end up ahead of the API route. It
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
    api_route, frontend_route = dev_main._caddy_routes(api_server.server_address[1], frontend_server.server_address[1])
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
def test_rust_settings_come_from_the_backend_settings_the_python_api_uses(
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
        # as typed: the Rust side trims and lower-cases them like Settings.allowed_emails does.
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
        # The email scan's defaults and the Gmail token file Python's OAuth callback writes.
        "GOOGLE_TOKEN_FILE": str(GOOGLE_TOKEN_FILE),
        "EMAIL_SCAN_LABELS": "Cooking,Dinner",
        "EMAIL_SCAN_INBOX_LOOKBACK_DAYS": "12",
        "EMAIL_SCAN_MAX_PER_FOLDER": "0",
    }
