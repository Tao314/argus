"""T1: auto-upgrade desired version: env override, stable-hash grayscale,
upgrade_failed event storage. Shares the temp DB set up by test_api
(same process); tests run in file order."""
import os
from datetime import datetime, timezone

from fastapi.testclient import TestClient  # noqa: E402

from server.app import _desired_version_for, app  # noqa: E402
from server.models import User  # noqa: E402
from server.security import hash_password  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402
from server.version import APP_VERSION, get_desired_agent_version  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

EMAIL = "auth-upg@example.com"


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

NOW = datetime.now(timezone.utc).isoformat()


def _register(name):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64",
                                        "cpu_cores": 2, "mem_total_gb": 4.0,
                                        "metric_scope": "host"})
    assert r.status_code == 201, r.text
    return r.json()


def _report(agent_id, token, batch_id, agent_version="0.0.9", upgrade_status=""):
    points = [{"ts": NOW, "cpu_pct": 32.0, "mem_pct": 68.0, "load1": 0.42,
               "uptime_sec": 1000000,
               "disks": [{"mount": "/", "pct": 54.0, "used_gb": 43.2, "total_gb": 80.0}]}]
    return client.post(f"/api/hosts/{agent_id}/report",
                       json={"batch_id": batch_id, "agent_version": agent_version,
                             "upgrade_status": upgrade_status,
                             "points": points, "processes": []},
                       headers={"X-Agent-Token": token})


def test_rollout_100_returns_desired_version(monkeypatch):
    monkeypatch.delenv("ARGUS_ROLLOUT_PERCENT", raising=False)
    monkeypatch.delenv("ARGUS_DESIRED_AGENT_VERSION", raising=False)
    reg = _register("upg-100")
    r = _report(reg["agent_id"], reg["bootstrap_token"], "upg-b1")
    assert r.status_code == 200, r.text
    assert r.json()["desired_version"] == APP_VERSION


def test_rollout_0_keeps_current_version(monkeypatch):
    monkeypatch.setenv("ARGUS_ROLLOUT_PERCENT", "0")
    reg = _register("upg-0")
    r = _report(reg["agent_id"], reg["bootstrap_token"], "upg-b2",
                agent_version="0.0.9")
    assert r.status_code == 200, r.text
    assert r.json()["desired_version"] == "0.0.9"


def test_desired_version_env_override(monkeypatch):
    monkeypatch.setenv("ARGUS_DESIRED_AGENT_VERSION", "9.9.9")
    monkeypatch.delenv("ARGUS_ROLLOUT_PERCENT", raising=False)
    assert get_desired_agent_version() == "9.9.9"
    reg = _register("upg-env")
    r = _report(reg["agent_id"], reg["bootstrap_token"], "upg-b3")
    assert r.json()["desired_version"] == "9.9.9"


def test_grayscale_is_stable_per_host(monkeypatch):
    monkeypatch.setenv("ARGUS_ROLLOUT_PERCENT", "50")
    monkeypatch.delenv("ARGUS_DESIRED_AGENT_VERSION", raising=False)
    reg = _register("upg-stable")
    first = _report(reg["agent_id"], reg["bootstrap_token"], "upg-b4",
                    agent_version="0.0.9").json()["desired_version"]
    # Same host, same inputs -> same answer every time (stable hash).
    assert _desired_version_for(reg["agent_id"], "0.0.9") == first
    assert _desired_version_for(reg["agent_id"], "0.0.9") == first


def test_grayscale_distribution_roughly_matches_percent():
    # 200 synthetic ids at 25%: expect ~50 in, with a wide tolerance
    # (binomial sd ~6; 25-75 is far outside noise).
    os.environ.pop("ARGUS_DESIRED_AGENT_VERSION", None)
    os.environ["ARGUS_ROLLOUT_PERCENT"] = "25"
    try:
        picked = sum(1 for i in range(200)
                     if _desired_version_for(f"agt_dist_{i:03d}", "0.0.9") == APP_VERSION)
    finally:
        os.environ.pop("ARGUS_ROLLOUT_PERCENT", None)
    assert 25 <= picked <= 75, f"picked {picked}/200 at 25%"


def test_upgrade_failed_event_is_stored_and_listed(monkeypatch):
    monkeypatch.delenv("ARGUS_ROLLOUT_PERCENT", raising=False)
    monkeypatch.delenv("ARGUS_DESIRED_AGENT_VERSION", raising=False)
    reg = _register("upg-failed")
    r = _report(reg["agent_id"], reg["bootstrap_token"], "upg-b6",
                upgrade_status="upgrade_failed:0.2.0")
    assert r.status_code == 200, r.text
    hosts = client.get("/api/hosts", headers=_auth()).json()["hosts"]
    mine = [h for h in hosts if h["agent_id"] == reg["agent_id"]]
    assert mine and mine[0]["upgrade_status"] == "upgrade_failed:0.2.0"
    detail = client.get(f"/api/hosts/{reg['agent_id']}", headers=_auth()).json()
    assert detail["upgrade_status"] == "upgrade_failed:0.2.0"
