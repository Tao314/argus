"""T1: host lifecycle (Phase 5) — reissue install command, soft-delete,
report action=delete, cleanup confirm. Shares the temp DB set up by the
earlier test modules (same process); all assertions are by agent_id, never
by global totals."""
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
NOW = datetime.now(timezone.utc).isoformat()
EMAIL = "lifecycle@example.com"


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


def _register(name):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux",
                                        "arch": "x86_64", "metric_scope": "host"})
    assert r.status_code == 201, r.text
    return r.json()


def _report(agent_id, token, batch_id="b1"):
    points = [{"ts": NOW, "cpu_pct": 32.0, "mem_pct": 68.0, "load1": 0.42,
               "uptime_sec": 1000000,
               "disks": [{"mount": "/", "pct": 54.0, "used_gb": 43.2, "total_gb": 80.0}]}]
    return client.post(f"/api/hosts/{agent_id}/report",
                       json={"batch_id": batch_id, "agent_version": "0.1.0",
                             "points": points, "processes": []},
                       headers={"X-Agent-Token": token})


def _first_token(reg):
    r = _report(reg["agent_id"], reg["bootstrap_token"])
    assert r.status_code == 200, r.text
    assert r.json()["action"] == "none"
    return r.json()["agent_token"]


def test_reissue_rotates_tokens_and_keeps_agent_id():
    reg = _register("vps-reissue")
    old_token = _first_token(reg)
    r = client.post(f"/api/hosts/{reg['agent_id']}/reissue-install",
                    headers=_auth())
    assert r.status_code == 200, r.text
    data = r.json()
    assert data["agent_id"] == reg["agent_id"]
    assert data["bootstrap_token"] != reg["bootstrap_token"]
    assert data["bootstrap_token"] in data["install_command"]
    assert reg["agent_id"] in data["install_command"]
    # Old bootstrap AND old persistent token are both dead at once.
    assert _report(reg["agent_id"], reg["bootstrap_token"],
                   batch_id="b-old-boot").status_code == 401
    assert _report(reg["agent_id"], old_token,
                   batch_id="b-old-agent").status_code == 401
    # New bootstrap works once and issues a fresh persistent token.
    r2 = _report(reg["agent_id"], data["bootstrap_token"], batch_id="b-new")
    assert r2.status_code == 200, r2.text
    assert r2.json()["agent_token"]
    assert _report(reg["agent_id"], data["bootstrap_token"],
                   batch_id="b-new2").status_code == 401


def test_reissue_requires_login_and_unknown_host_404():
    reg = _register("vps-reissue-auth")
    assert client.post(
        f"/api/hosts/{reg['agent_id']}/reissue-install").status_code == 401
    assert client.post("/api/hosts/agt_doesnotexist/reissue-install",
                       headers=_auth()).status_code == 404


def test_delete_hides_host_and_report_says_delete():
    reg = _register("vps-delete")
    token = _first_token(reg)
    r = client.delete(f"/api/hosts/{reg['agent_id']}", headers=_auth())
    assert r.status_code == 200, r.text
    assert r.json() == {"deleted": True, "agent_id": reg["agent_id"]}
    # Gone from the normal overview and detail views.
    ids = [h["agent_id"] for h in client.get("/api/hosts", headers=_auth()).json()["hosts"]]
    assert reg["agent_id"] not in ids
    assert client.get(f"/api/hosts/{reg['agent_id']}", headers=_auth()).status_code == 404
    # Next report is told to self-delete, and no points are stored.
    r2 = _report(reg["agent_id"], token, batch_id="b-del")
    assert r2.status_code == 200, r2.text
    assert r2.json()["action"] == "delete"
    assert r2.json()["points_stored"] == 0
    # Deleting again, or deleting an unknown id, returns the same shape.
    assert client.delete(f"/api/hosts/{reg['agent_id']}",
                         headers=_auth()).json() == {"deleted": True,
                                                     "agent_id": reg["agent_id"]}
    assert client.delete("/api/hosts/agt_doesnotexist",
                         headers=_auth()).json() == {"deleted": True,
                                                     "agent_id": "agt_doesnotexist"}


def test_delete_requires_login():
    reg = _register("vps-delete-auth")
    assert client.delete(f"/api/hosts/{reg['agent_id']}").status_code == 401


def test_deleted_list_and_cleanup_confirm():
    reg = _register("vps-cleanup")
    token = _first_token(reg)
    client.delete(f"/api/hosts/{reg['agent_id']}", headers=_auth())
    rows = client.get("/api/hosts?deleted=1", headers=_auth()).json()["hosts"]
    row = [h for h in rows if h["agent_id"] == reg["agent_id"]]
    assert len(row) == 1 and row[0]["cleanup_confirmed"] is False
    assert row[0]["deleted_at"]
    # Agent confirms after self-deleting; centre records it as cleaned.
    r = client.post(f"/api/hosts/{reg['agent_id']}/cleanup-confirm",
                    headers={"X-Agent-Token": token})
    assert r.status_code == 200, r.text
    assert r.json() == {"ok": True}
    rows = client.get("/api/hosts?deleted=1", headers=_auth()).json()["hosts"]
    row = [h for h in rows if h["agent_id"] == reg["agent_id"]][0]
    assert row["cleanup_confirmed"] is True
    # Confirm is idempotent; a wrong token is rejected.
    assert client.post(f"/api/hosts/{reg['agent_id']}/cleanup-confirm",
                       headers={"X-Agent-Token": "wrong"}).status_code == 401
    assert client.post("/api/hosts/agt_doesnotexist/cleanup-confirm",
                       headers={"X-Agent-Token": token}).status_code == 404
