"""T1: install-command centre address when the reverse proxy does not
forward the real Host header (the centre then only sees 127.0.0.1).

Backend: a loopback/private Host falls back to the browser's Origin,
then Referer; a real Host is still preferred; nothing usable falls back
to http://127.0.0.1:7000. Shares the temp DB set up by test_api (same
process); tests run in file order."""
import os
import secrets
import tempfile
from datetime import datetime, timedelta, timezone
from types import SimpleNamespace

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402
from server.models import User, UserSession  # noqa: E402
from server.security import hash_password, public_centre_url, token_hash  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

DOMAIN = "https://argus.tao314.top"


def _req(host=None, origin=None, referer=None, proto=None, scheme="http"):
    headers = {}
    if host is not None:
        headers["host"] = host
    if origin is not None:
        headers["origin"] = origin
    if referer is not None:
        headers["referer"] = referer
    if proto is not None:
        headers["x-forwarded-proto"] = proto
    return SimpleNamespace(headers=headers, url=SimpleNamespace(scheme=scheme))


def test_real_host_still_preferred():
    assert public_centre_url(_req(host="argus.tao314.top", proto="https")) == DOMAIN
    assert public_centre_url(_req(host="argus.tao314.top:8443", proto="https")) == \
        "https://argus.tao314.top:8443"


def test_loopback_host_falls_back_to_origin():
    r = _req(host="127.0.0.1:7000", origin=DOMAIN)
    assert public_centre_url(r) == DOMAIN
    r = _req(host="localhost", origin=DOMAIN)
    assert public_centre_url(r) == DOMAIN


def test_loopback_host_falls_back_to_referer():
    r = _req(host="127.0.0.1", referer=DOMAIN + "/#overview")
    assert public_centre_url(r) == DOMAIN


def test_private_host_falls_back_to_origin():
    r = _req(host="192.168.1.10:7000", origin=DOMAIN)
    assert public_centre_url(r) == DOMAIN
    r = _req(host="10.0.0.5", origin=DOMAIN)
    assert public_centre_url(r) == DOMAIN


def test_origin_keeps_only_scheme_and_host():
    r = _req(host="127.0.0.1", origin=DOMAIN + "/x?y=1#z")
    assert public_centre_url(r) == DOMAIN
    r = _req(host="127.0.0.1", origin="javascript:alert(1)")
    assert public_centre_url(r) == "http://127.0.0.1:7000"


def test_no_usable_header_falls_back():
    assert public_centre_url(_req()) == "http://127.0.0.1:7000"
    assert public_centre_url(None) == "http://127.0.0.1:7000"


def _register_via_api(headers):
    r = client.post("/api/hosts", json={"name": "vps-cmd", "os": "Linux", "arch": "x86_64",
                                        "cpu_cores": 2, "mem_total_gb": 4.0,
                                        "metric_scope": "host"}, headers=headers)
    assert r.status_code == 201, r.text
    return r.json()


def test_register_returns_domain_when_host_is_loopback():
    reg = _register_via_api({"Host": "127.0.0.1", "Origin": DOMAIN})
    assert DOMAIN in reg["install_command"], reg["install_command"]
    assert "127.0.0.1" not in reg["install_command"]
    globals()["HOST_CMD"] = reg


def test_reissue_returns_domain_when_host_is_loopback():
    reg = globals()["HOST_CMD"]
    db = SessionLocal()
    user = User(tenant_id="default", email="cmd@example.com",
                password_hash=hash_password("Password123"), role="admin")
    db.add(user)
    db.commit()
    token = secrets.token_urlsafe(24)
    db.add(UserSession(tenant_id="default", user_id=user.id,
                       token_hash=token_hash(token),
                       expires_at=datetime.now(timezone.utc) + timedelta(days=1)))
    db.commit()
    db.close()
    r = client.post(f"/api/hosts/{reg['agent_id']}/reissue-install", json={},
                    headers={"Host": "127.0.0.1", "Origin": DOMAIN,
                             "Authorization": f"Bearer {token}"})
    assert r.status_code == 200, r.text
    assert DOMAIN in r.json()["install_command"], r.json()["install_command"]
    assert "127.0.0.1" not in r.json()["install_command"]
    assert r.json()["agent_id"] == reg["agent_id"]
