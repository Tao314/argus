"""T1: overview playback contract — GET /api/hosts returns the latest
report batch's points (oldest first) plus its batch_id, so the frontend
can play them back one per sample interval. No points are invented."""
import os
import tempfile
from datetime import datetime, timedelta, timezone

os.environ.setdefault("ARGUS_DB_URL",
                      "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name)

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.models import User  # noqa: E402
from server.security import hash_password  # noqa: E402
from server.db import Base, SessionLocal, engine  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

EMAIL = "auth-play@example.com"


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

BASE = datetime.now(timezone.utc)


def _ts(offset_sec):
    return (BASE + timedelta(seconds=offset_sec)).isoformat()


def _register(name):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64",
                                        "cpu_cores": 2, "mem_total_gb": 4.0,
                                        "metric_scope": "host"})
    assert r.status_code == 201, r.text
    return r.json()


def _report(agent_id, token, batch_id, points):
    return client.post(f"/api/hosts/{agent_id}/report",
                       json={"batch_id": batch_id, "agent_version": "0.1.0",
                             "points": points, "processes": []},
                       headers={"X-Agent-Token": token})


def _points(prefix, cpus):
    return [{"ts": _ts(i * 5), "cpu_pct": c, "mem_pct": 40.0 + i,
             "load1": 0.1 * (i + 1), "load5": 0.2 * (i + 1),
             "load15": 0.3 * (i + 1),
             "net_rx_mbps": 1.5 * (i + 1), "net_tx_mbps": 0.5 * (i + 1),
             "uptime_sec": 1000 + i * 5,
             "disks": [{"mount": "/", "pct": 20.0 + i,
                        "used_gb": 20.0 + i, "total_gb": 100.0}]}
            for i, c in enumerate(cpus)]


def _row(agent_id):
    rows = client.get("/api/hosts", headers=_auth()).json()["hosts"]
    return [h for h in rows if h["agent_id"] == agent_id][0]


def test_overview_returns_latest_batch_points_in_order():
    reg = _register("vps-playback")
    r = _report(reg["agent_id"], reg["bootstrap_token"], "b1",
                _points("b1", [10.0, 20.0, 30.0]))
    assert r.status_code == 200, r.text
    token = r.json()["agent_token"]
    r = _report(reg["agent_id"], token, "b2", _points("b2", [41.0, 42.0]))
    assert r.status_code == 200, r.text
    row = _row(reg["agent_id"])
    # Only the latest batch, oldest first, with its batch id.
    assert row["batch_id"] == "b2"
    assert [p["cpu_pct"] for p in row["points"]] == [41.0, 42.0]
    assert [p["net_rx_mbps"] for p in row["points"]] == [1.5, 3.0]
    assert [p["net_tx_mbps"] for p in row["points"]] == [0.5, 1.0]
    assert [p["disk_pct"] for p in row["points"]] == [20.0, 21.0]
    assert [p["disk_mount"] for p in row["points"]] == ["/", "/"]
    assert [p["load1"] for p in row["points"]] == [0.1, 0.2]
    assert [p["load5"] for p in row["points"]] == [0.2, 0.4]
    assert [p["load15"] for p in row["points"]] == [0.3, 0.6]
    # Latest scalars still come from the last point of the latest batch.
    assert row["cpu_pct"] == 42.0 and row["load1"] == 0.2
    assert row["load5"] == 0.4 and row["load15"] == 0.6
    assert row["status"] == "Normal"


def test_overview_points_empty_before_first_report():
    reg = _register("vps-never-reported")
    row = _row(reg["agent_id"])
    assert row["batch_id"] is None
    assert row["points"] == []
    assert row["status"] == "Offline"


def test_overview_points_capped_at_twelve():
    reg = _register("vps-many-points")
    pts = _points("big", [float(i) for i in range(14)])
    # 14 points across 70 s of sampling; batch cap is 12 in the response.
    r = _report(reg["agent_id"], reg["bootstrap_token"], "big1", pts)
    assert r.status_code == 200, r.text
    row = _row(reg["agent_id"])
    assert len(row["points"]) == 12
    assert row["points"][0]["cpu_pct"] == 0.0
    assert row["points"][-1]["cpu_pct"] == 11.0
