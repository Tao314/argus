"""T1: registration, report idempotency, offline + overview ordering.
DB is a temp SQLite file, set before importing the app."""
import os
import tempfile
from datetime import datetime, timezone

os.environ["ARGUS_DB_URL"] = "sqlite:///" + tempfile.NamedTemporaryFile(suffix=".db", delete=False).name

from fastapi.testclient import TestClient  # noqa: E402

import pytest  # noqa: E402

from server.app import _current_user, app  # noqa: E402
from server.db import Base, engine  # noqa: E402
from server.models import User  # noqa: E402

Base.metadata.create_all(bind=engine)
client = TestClient(app)

@pytest.fixture(autouse=True)
def _authed_user():
    """Overview / detail / history now require login, but test_api runs
    before test_auth in the same process and shared DB: creating a real
    user here would close registration and break test_auth's first-user
    tests. Override the auth dependency instead; no DB user is created."""
    app.dependency_overrides[_current_user] = lambda: User(
        tenant_id="default", email="auth-api@example.com", role="admin")
    yield
    app.dependency_overrides.pop(_current_user, None)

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


def test_overview_offline_first_and_aggregate_disk():
    reg = _register("vps-offline")
    # Never reported -> Offline; all Offline rows precede any Normal row.
    hosts = client.get("/api/hosts").json()["hosts"]
    statuses = [h["status"] for h in hosts]
    assert statuses == sorted(statuses, key=lambda s: {"Offline": 0, "Critical": 1, "Warning": 2, "Normal": 3}[s])
    assert [h for h in hosts if h["agent_id"] == reg["agent_id"]][0]["status"] == "Offline"
    # Card disk is total used / total capacity over real mounts.
    reg2 = _register("vps-disk", scope="container")
    r = _report(reg2["agent_id"], reg2["bootstrap_token"], cpu=10.0,
                disks=[{"mount": "/", "pct": 52.0, "used_gb": 41.6, "total_gb": 80.0},
                       {"mount": "/data", "pct": 96.0, "used_gb": 480.0, "total_gb": 500.0}])
    assert r.status_code == 200
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg2["agent_id"]][0]
    assert abs(row["disk_pct"] - 100.0 * 521.6 / 580.0) < 1e-9
    assert row["disk_mount"] == "/data"
    assert row["metric_scope"] == "container" and row["status"] == "Critical"


def test_report_excludes_snap_mounts_from_disk():
    # /snap 100% 不参与磁盘总口径：总览显示真实磁盘，历史里也没有它。
    reg = _register("vps-snap")
    r = _report(reg["agent_id"], reg["bootstrap_token"], cpu=10.0,
                disks=[{"mount": "/snap/core20/1234", "pct": 100.0, "used_gb": 1.0, "total_gb": 1.0},
                       {"mount": "/", "pct": 40.0, "used_gb": 32.0, "total_gb": 80.0}])
    assert r.status_code == 200
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    assert row["disk_pct"] == 40.0 and row["disk_mount"] == "/"
    hist = client.get(f"/api/hosts/{reg['agent_id']}/history?range=3h").json()
    assert [m["mount"] for m in hist["disk_mounts"]] == ["/"]
    assert [m["mount"] for m in hist["mounts"]] == ["/"]


def test_report_only_snap_mounts_shows_disk_na():
    # 只剩这类挂载：磁盘 None（前端显示 N/A），不造 0，不存 DiskPoint。
    reg = _register("vps-snap-only")
    r = _report(reg["agent_id"], reg["bootstrap_token"], cpu=10.0,
                disks=[{"mount": "/snap/snapd/999", "pct": 100.0, "used_gb": 1.0, "total_gb": 1.0}])
    assert r.status_code == 200
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    assert row["disk_pct"] is None and row["disk_mount"] is None
    hist = client.get(f"/api/hosts/{reg['agent_id']}/history?range=3h").json()
    assert hist["disk_mounts"] == [] and hist["mounts"] == []


def test_overview_row_has_ip_swap_and_disk_io():
    # The overview table shows IP, Swap and disk I/O: they must come
    # from GET /api/hosts itself (scalars + latest-batch points).
    reg = _register("vps-table")
    points = [{"ts": NOW, "cpu_pct": 21.3, "mem_pct": 39.2, "load1": 0.13,
               "load5": 0.11, "load15": 0.09, "uptime_sec": 1000000,
               "swap_pct": 12.0, "disk_read_mbps": 9.6, "disk_write_mbps": 6.4,
               "disks": [{"mount": "/", "pct": 24.3, "used_gb": 19.4, "total_gb": 80.0}]}]
    r = client.post(f"/api/hosts/{reg['agent_id']}/report",
                    json={"batch_id": "b1", "agent_version": "0.1.1",
                          "points": points, "processes": []},
                    headers={"X-Agent-Token": reg["bootstrap_token"]})
    assert r.status_code == 200, r.text
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    # TestClient's peer address is recorded as the report IP.
    assert row["last_report_ip"]
    assert row["swap_pct"] == 12.0
    assert row["disk_read_mbps"] == 9.6 and row["disk_write_mbps"] == 6.4
    assert row["points"][0]["swap_pct"] == 12.0
    assert row["points"][0]["disk_read_mbps"] == 9.6
    assert row["points"][0]["disk_write_mbps"] == 6.4
    # Expand layer specs come from the same row: registration specs
    # (cores / memory) + worst-mount disk total from the latest point.
    # host_info was never reported here, so model / Swap total are None
    # (the frontend omits those items instead of inventing values).
    assert row["cpu_cores"] == 2 and row["mem_total_gb"] == 4.0
    assert row["disk_total_gb"] == 80.0
    assert row["cpu_model"] is None and row["swap_total_gb"] is None


def test_overview_timestamps_carry_utc_offset():
    # SQLite drops tzinfo on read: a naive ISO string without an
    # offset makes the browser parse it as local time, so Last Seen
    # drifts by the UTC offset (live showed "8 小时前" on hosts that
    # had just reported, in CST = UTC+8). API datetimes must carry
    # an explicit +00:00.
    reg = _register("vps-tz")
    r = _report(reg["agent_id"], reg["bootstrap_token"])
    assert r.status_code == 200, r.text
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    assert row["last_report_at"].endswith("+00:00"), row["last_report_at"]
    assert row["points"][0]["ts"].endswith("+00:00"), row["points"][0]["ts"]


def test_version_and_health():
    assert client.get("/api/version").json() == {"version": "0.1.2"}
    assert client.get("/health").json() == {"ok": True}


def test_report_implausible_rates_stored_as_none():
    # Old Agent counter-underflow spike must not poison history:
    # impossible fields become None, the batch and its sane fields
    # (incl. a genuine 100 Gbps rate) are stored normally.
    reg = _register("vps-spike")
    points = [{"ts": NOW, "cpu_pct": 10.0, "mem_pct": 20.0,
               "net_rx_mbps": 14_770_325_469_226.0, "net_tx_mbps": 100_000.0,
               "disk_read_mbps": -5.0, "disk_write_mbps": 800_000.0,
               "disks": [{"mount": "/", "pct": 40.0, "used_gb": 32.0, "total_gb": 80.0}]}]
    r = client.post(f"/api/hosts/{reg['agent_id']}/report",
                    json={"batch_id": "b1", "agent_version": "0.1.1",
                          "points": points, "processes": []},
                    headers={"X-Agent-Token": reg["bootstrap_token"]})
    assert r.status_code == 200, r.text
    assert r.json()["points_stored"] == 1
    row = [h for h in client.get("/api/hosts").json()["hosts"]
           if h["agent_id"] == reg["agent_id"]][0]
    assert row["net_rx_mbps"] is None and row["net_tx_mbps"] == 100_000.0
    assert row["disk_read_mbps"] is None and row["disk_write_mbps"] == 800_000.0
