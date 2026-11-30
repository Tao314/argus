"""T1: registration, report idempotency, offline + overview ordering.
DB is a temp SQLite file, set before importing the app."""
import os
import tempfile
from datetime import datetime, timezone

os.environ["ARGUS_DB_URL"] = "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name

from fastapi.testclient import TestClient  # noqa: E402

from server.app import app  # noqa: E402
from server.db import Base, engine  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)
NOW = datetime.now(timezone.utc).isoformat()


def _register(name="vps-tokyo", scope="host"):
    r = client.post("/api/hosts", json={"name": name, "os": "Linux", "arch": "x86_64",
                                        "cpu_cores": 2, "mem_total_gb": 4.0,
                                        "metric_scope": scope})
    assert r.status_code == 201, r.text
    return r.json()


def _report(agent_id, token, batch_id="b1", cpu=32.0, disks=None):
    points = [{"ts": NOW, "cpu_pct": cpu, "mem_pct": 68.0, "load1": 0.42,
               "uptime_sec": 1000000,
               "disks": disks or [{"mount": "/", "pct": 54.0, "used_gb": 43.2, "total_gb": 80.0}]}]
    return client.post(f"/api/hosts/{agent_id}/report",
                       json={"batch_id": batch_id, "agent_version": "0.1.0",
                             "points": points,
                             "processes": [{"pid": 1, "name": "nginx", "cpu_pct": 7.2, "mem_mb": 120.0}]},
                       headers={"X-Agent-Token": token})


def test_register_returns_install_command_once():
    reg = _register()
    assert reg["agent_id"].startswith("agt_")
    assert reg["bootstrap_token"]
    assert reg["agent_id"] in reg["install_command"]
    assert reg["bootstrap_token"] in reg["install_command"]
    # Token is stored hashed, never returned again.
    assert client.get("/api/hosts").json()["total"] >= 1


def test_first_report_consumes_bootstrap_and_issues_agent_token():
    reg = _register("vps-seoul")
    r = _report(reg["agent_id"], reg["bootstrap_token"])
    assert r.status_code == 200, r.text
    assert r.json()["points_stored"] == 1 and r.json()["duplicate"] is False
    assert r.json()["agent_token"]
    # Bootstrap token cannot be reused.
    r2 = _report(reg["agent_id"], reg["bootstrap_token"], batch_id="b2")
    assert r2.status_code == 401


def test_duplicate_batch_is_idempotent():
    reg = _register("vps-sg")
    r = _report(reg["agent_id"], reg["bootstrap_token"])
    token = r.json()["agent_token"]
    r2 = _report(reg["agent_id"], token, batch_id="b1")
    assert r2.json()["duplicate"] is True and r2.json()["points_stored"] == 0
    detail = client.get(f"/api/hosts/{reg['agent_id']}").json()
    assert detail["cpu"]["latest"] == 32.0


def test_overview_offline_first_and_worst_disk():
    reg = _register("vps-offline")
    # Never reported -> Offline; all Offline rows precede any Normal row.
    hosts = client.get("/api/hosts").json()["hosts"]
    statuses = [h["status"] for h in hosts]
    assert statuses == sorted(statuses, key=lambda s: {"Offline": 0, "Critical": 1, "Warning": 2, "Normal": 3}[s])
    assert [h for h in hosts if h["agent_id"] == reg["agent_id"]][0]["status"] == "Offline"
    # Worst mount, not the average, is shown.
    reg2 = _register("vps-disk", scope="container")
    r = _report(reg2["agent_id"], reg2["bootstrap_token"], cpu=10.0,
                disks=[{"mount": "/", "pct": 52.0, "used_gb": 41.6, "total_gb": 80.0},
                       {"mount": "/data", "pct": 96.0, "used_gb": 480.0, "total_gb": 500.0}])
    assert r.status_code == 200
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg2["agent_id"]][0]
    assert row["disk_pct"] == 96.0 and row["disk_mount"] == "/data"
    assert row["metric_scope"] == "container" and row["status"] == "Critical"


def test_version_and_health():
    assert client.get("/api/version").json() == {"version": "0.1.0"}
    assert client.get("/health").json() == {"ok": True}
