"""Monitoring-data APIs require login; the per-host status probe stays
public. Covers the 2026-11-30 fix: GET /api/hosts, detail and history
used to be readable without any token (login only gated the page)."""
import os
import tempfile
from datetime import datetime, timezone

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402
from server.models import User  # noqa: E402
from server.security import hash_password  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

EMAIL = "auth-authz@example.com"
NOW = datetime.now(timezone.utc).isoformat()


def _login_token():
    db = SessionLocal()
    if not db.query(User).filter_by(email=EMAIL).one_or_none():
        db.add(User(tenant_id="default", email=EMAIL,
                    password_hash=hash_password("Password123"), role="admin"))
        db.commit()
    db.close()
    r = client.post("/api/auth/login",
                    json={"email": EMAIL, "password": "Password123"})
    assert r.status_code == 200, r.text
    return r.json()["token"]


def _auth():
    return {"Authorization": f"Bearer {_login_token()}"}


def _register(name="vps-authz"):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64"})
    assert r.status_code == 201, r.text
    return r.json()


def test_monitoring_reads_require_login():
    reg = _register()
    assert client.get("/api/hosts").status_code == 401
    assert client.get(f"/api/hosts/{reg['agent_id']}").status_code == 401
    assert client.get(f"/api/hosts/{reg['agent_id']}/history").status_code == 401
    # Bad token is also rejected, not treated as anonymous.
    bad = {"Authorization": "Bearer deadbeef"}
    assert client.get("/api/hosts", headers=bad).status_code == 401
    # Logged in, all three read fine.
    assert client.get("/api/hosts", headers=_auth()).status_code == 200
    assert client.get(f"/api/hosts/{reg['agent_id']}", headers=_auth()).status_code == 200
    assert client.get(f"/api/hosts/{reg['agent_id']}/history",
                      headers=_auth()).status_code == 200


def test_status_endpoint_is_public_per_host():
    reg = _register("vps-authz-status")
    # Unknown agent_id: 404, no existence leak.
    assert client.get("/api/hosts/agt_nope/status").status_code == 404
    # Never reported: online false, last_report_at null, no metrics.
    r = client.get(f"/api/hosts/{reg['agent_id']}/status")
    assert r.status_code == 200, r.text
    body = r.json()
    assert body == {"agent_id": reg["agent_id"], "online": False,
                    "last_report_at": None}
    # After one report the same endpoint shows it online.
    points = [{"ts": NOW, "cpu_pct": 10.0, "mem_pct": 50.0,
               "disks": [{"mount": "/", "pct": 30.0, "used_gb": 24.0, "total_gb": 80.0}]}]
    r = client.post(f"/api/hosts/{reg['agent_id']}/report",
                    json={"batch_id": "s1", "agent_version": "0.1.1",
                          "points": points, "processes": []},
                    headers={"X-Agent-Token": reg["bootstrap_token"]})
    assert r.status_code == 200, r.text
    body = client.get(f"/api/hosts/{reg['agent_id']}/status").json()
    assert body["online"] is True
    assert body["last_report_at"] and body["last_report_at"].endswith("+00:00")
    assert set(body) == {"agent_id", "online", "last_report_at"}


def test_status_endpoint_404_for_deleted_host():
    reg = _register("vps-authz-deleted")
    assert client.delete(f"/api/hosts/{reg['agent_id']}",
                         headers=_auth()).status_code == 200
    assert client.get(f"/api/hosts/{reg['agent_id']}/status").status_code == 404


def test_public_liveness_endpoints_still_open():
    assert client.get("/api/version").status_code == 200
    assert client.get("/health").status_code == 200
